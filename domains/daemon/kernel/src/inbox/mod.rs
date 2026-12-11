pub mod pairing;
#[cfg(test)]
mod tests;

pub use pairing::{AccessProfile, MAX_PAIRING_CODE_ATTEMPTS, PAIRING_CODE_TTL_MS, PairingService};

use async_trait::async_trait;
use pi_plugin::channel::{
    InboundEnvelope, InboundKind, InboxAdmitError, InboxReceipt, InboxSink, ThreadKey,
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::storage::classify_sqlite_error;
use crate::{DaemonError, DaemonStore};
use pairing::{is_owner_in_conn, is_six_digit_code, redeem_code_in_tx, require_non_empty};

/// 24-hour idempotency retention window for `InboundEnvelope::dedupe_key`.
pub const DEDUPE_TTL_MS: i64 = 24 * 60 * 60 * 1_000;

/// Default 15-second burst debounce/coalesce window for `InboundKind::Alert` carrying `coalesce_key`.
pub const DEFAULT_ALERT_COALESCE_WINDOW_MS: i64 = 15_000;

/// Deterministic admission result returned by [`DurableInbox::admit`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum AdmitOutcome {
    Queued {
        receipt_id: String,
        access_profile: AccessProfile,
        ready_at_ms: i64,
    },
    Coalesced {
        receipt_id: String,
        access_profile: AccessProfile,
        batch_len: usize,
        ready_at_ms: i64,
    },
    Deduplicated {
        receipt_id: String,
    },
    Paired {
        receipt_id: String,
        channel_id: String,
        owner_user_id: String,
        default_route: ThreadKey,
    },
    Dropped {
        reason: String,
    },
}

impl AdmitOutcome {
    pub fn to_receipt(&self) -> InboxReceipt {
        match self {
            Self::Queued { receipt_id, .. } | Self::Paired { receipt_id, .. } => {
                InboxReceipt::accepted(receipt_id.clone())
            }
            Self::Coalesced { receipt_id, .. } => InboxReceipt {
                receipt_id: receipt_id.clone(),
                deduplicated: false,
                coalesced: true,
                ignored: false,
            },
            Self::Deduplicated { receipt_id } => InboxReceipt {
                receipt_id: receipt_id.clone(),
                deduplicated: true,
                coalesced: false,
                ignored: false,
            },
            Self::Dropped { .. } => InboxReceipt::ignored(),
        }
    }

    pub fn receipt_id(&self) -> Option<&str> {
        match self {
            Self::Queued { receipt_id, .. }
            | Self::Coalesced { receipt_id, .. }
            | Self::Deduplicated { receipt_id }
            | Self::Paired { receipt_id, .. } => Some(receipt_id.as_str()),
            Self::Dropped { .. } => None,
        }
    }

    pub fn is_dropped(&self) -> bool {
        matches!(self, Self::Dropped { .. })
    }
}

/// Exclusive per-thread lease claimed from [`DurableInbox`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxClaim {
    pub claim_id: String,
    pub event_id: String,
    pub thread: ThreadKey,
    pub access_profile: AccessProfile,
    pub envelopes: Vec<InboundEnvelope>,
    pub coalesce_key: Option<String>,
    pub created_at_ms: i64,
    pub ready_at_ms: i64,
    pub claimed_at_ms: i64,
    pub attempt_count: u32,
    pub recovered_from_crash: bool,
}

impl InboxClaim {
    pub fn primary_envelope(&self) -> Option<&InboundEnvelope> {
        self.envelopes.first()
    }
}

/// SQLite-backed durable event inbox with 24h deduplication, 15s burst alert coalescing,
/// pairing interception, spoof-resistant principal verification, and per-thread single-run leases.
#[derive(Debug, Clone)]
pub struct DurableInbox {
    store: DaemonStore,
    pairing: PairingService,
}

impl DurableInbox {
    pub fn new(store: DaemonStore, pairing: PairingService) -> Self {
        Self { store, pairing }
    }

    pub fn store(&self) -> &DaemonStore {
        &self.store
    }

    pub fn pairing(&self) -> &PairingService {
        &self.pairing
    }

    /// Deterministically admits `envelope` at `now_ms`.
    ///
    /// - Intercepts 6-digit pairing prompts when an active code matches `(channel_id, code)`.
    /// - Recomputes `sender.is_verified_owner` from authoritative `owner_pairings` in `state.db`,
    ///   dropping unallowlisted non-owner messages before any session can boot.
    /// - Enforces 24-hour `(channel_id, dedupe_key)` idempotency and 15-second `coalesce_key`
    ///   alert batching inside a single `IMMEDIATE` SQLite transaction.
    pub fn admit(
        &self,
        mut envelope: InboundEnvelope,
        now_ms: i64,
    ) -> Result<AdmitOutcome, DaemonError> {
        let channel_id =
            require_non_empty(&envelope.thread.channel_id, "thread.channel_id")?.to_owned();
        let conversation_id =
            require_non_empty(&envelope.thread.conversation_id, "thread.conversation_id")?
                .to_owned();
        let sender_id =
            require_non_empty(&envelope.sender.external_user_id, "sender.external_user_id")?
                .to_owned();

        envelope.thread.channel_id = channel_id.clone();
        envelope.thread.conversation_id = conversation_id.clone();
        envelope.sender.external_user_id = sender_id.clone();
        envelope.received_at_ms.get_or_insert(now_ms);

        let dedupe_key = envelope
            .dedupe_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned);

        self.store.with_immediate_tx(|tx| {
            // 1. Intercept 6-digit one-time pairing codes before dropping unpaired principals.
            if let InboundKind::Prompt { text, .. } = &envelope.kind {
                let candidate = text.trim();
                if is_six_digit_code(candidate) {
                    if let Some(ref key) = dedupe_key
                        && let Some(existing_receipt) =
                            lookup_active_dedupe(tx, &channel_id, key, now_ms)?
                    {
                        return Ok(AdmitOutcome::Deduplicated {
                            receipt_id: existing_receipt,
                        });
                    }

                    if redeem_code_in_tx(
                        tx,
                        &channel_id,
                        &sender_id,
                        &envelope.thread,
                        candidate,
                        now_ms,
                    )? {
                        let receipt_id = Uuid::now_v7().to_string();
                        if let Some(ref key) = dedupe_key {
                            record_dedupe_key(tx, &channel_id, key, &receipt_id, now_ms)?;
                        }
                        return Ok(AdmitOutcome::Paired {
                            receipt_id,
                            channel_id,
                            owner_user_id: sender_id,
                            default_route: envelope.thread.clone(),
                        });
                    }
                }
            }

            // 2. Never trust adapter-supplied `sender.is_verified_owner`; verify against `state.db`.
            let authoritative_owner = is_owner_in_conn(tx, &channel_id, &sender_id)?;
            envelope.sender.is_verified_owner = authoritative_owner;

            if !authoritative_owner {
                return Ok(AdmitOutcome::Dropped {
                    reason: "unpaired non-owner message dropped".to_owned(),
                });
            }

            persist_authorized_envelope_in_tx(
                tx,
                envelope,
                AccessProfile::owner(),
                dedupe_key.as_deref(),
                now_ms,
            )
        })
    }

    /// Host-only trusted admission seam for daemon-internal events (`GlobalTimerTicker`,
    /// `daemon.sock` OS-user authenticated CLI commands). Never exposed through [`InboxSink`].
    pub fn admit_trusted(
        &self,
        envelope: InboundEnvelope,
        now_ms: i64,
    ) -> Result<AdmitOutcome, DaemonError> {
        self.store
            .with_immediate_tx(|tx| admit_trusted_in_tx(tx, envelope, now_ms))
    }

    /// Claims the oldest ready pending Inbox batch whose `ThreadKey` has no active lease,
    /// provided total active claims across all threads is strictly below `max_active`.
    pub fn claim_next_ready(
        &self,
        now_ms: i64,
        max_active: usize,
    ) -> Result<Option<InboxClaim>, DaemonError> {
        if max_active == 0 {
            return Ok(None);
        }

        self.store.with_immediate_tx(|tx| {
            let active_count: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM inbox_events WHERE status = 'claimed'",
                    [],
                    |row| row.get(0),
                )
                .map_err(classify_sqlite_error)?;
            let active_usize = usize::try_from(active_count).unwrap_or(usize::MAX);
            if active_usize >= max_active {
                return Ok(None);
            }

            let candidate = tx
                .query_row(
                    "SELECT seq, event_id, thread_json, access_profile_json, coalesce_key,
                            envelopes_json, created_at_ms, ready_at_ms, attempt_count,
                            recovered_from_crash
                     FROM inbox_events AS candidate
                     WHERE candidate.status = 'pending'
                       AND candidate.ready_at_ms <= ?1
                       AND NOT EXISTS (
                           SELECT 1
                           FROM inbox_events AS active
                           WHERE active.thread_key = candidate.thread_key
                             AND active.status = 'claimed'
                       )
                     ORDER BY candidate.ready_at_ms ASC, candidate.seq ASC
                     LIMIT 1",
                    params![now_ms],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, String>(5)?,
                            row.get::<_, i64>(6)?,
                            row.get::<_, i64>(7)?,
                            row.get::<_, i64>(8)?,
                            row.get::<_, i64>(9)?,
                        ))
                    },
                )
                .optional()
                .map_err(classify_sqlite_error)?;

            let Some((
                seq,
                event_id,
                thread_json,
                access_profile_json,
                coalesce_key,
                envelopes_json,
                created_at_ms,
                ready_at_ms,
                prev_attempts,
                recovered_flag,
            )) = candidate
            else {
                return Ok(None);
            };

            let claim_id = Uuid::now_v7().to_string();
            let attempt_count_i64 = prev_attempts.saturating_add(1);
            tx.execute(
                "UPDATE inbox_events
                 SET status = 'claimed',
                     claim_id = ?1,
                     claimed_at_ms = ?2,
                     updated_at_ms = ?2,
                     attempt_count = ?3
                 WHERE seq = ?4 AND status = 'pending'",
                params![claim_id, now_ms, attempt_count_i64, seq],
            )
            .map_err(classify_sqlite_error)?;

            let thread: ThreadKey = serde_json::from_str(&thread_json).map_err(|error| {
                DaemonError::FatalStorage(format!(
                    "corrupt inbox_events.thread_json for {event_id}: {error}"
                ))
            })?;
            let access_profile: AccessProfile = serde_json::from_str(&access_profile_json)
                .map_err(|error| {
                    DaemonError::FatalStorage(format!(
                        "corrupt inbox_events.access_profile_json for {event_id}: {error}"
                    ))
                })?;
            let envelopes: Vec<InboundEnvelope> =
                serde_json::from_str(&envelopes_json).map_err(|error| {
                    DaemonError::FatalStorage(format!(
                        "corrupt inbox_events.envelopes_json for {event_id}: {error}"
                    ))
                })?;

            Ok(Some(InboxClaim {
                claim_id,
                event_id,
                thread,
                access_profile,
                envelopes,
                coalesce_key,
                created_at_ms,
                ready_at_ms,
                claimed_at_ms: now_ms,
                attempt_count: u32::try_from(attempt_count_i64).unwrap_or(u32::MAX),
                recovered_from_crash: recovered_flag != 0,
            }))
        })
    }

    /// Marks an active lease completed, releasing the `ThreadKey` for subsequent queued runs.
    ///
    /// Idempotent when `claim_id` was already settled by the session host.
    pub fn complete_claim(&self, claim_id: &str, now_ms: i64) -> Result<(), DaemonError> {
        let claim_id = require_non_empty(claim_id, "claim_id")?;
        self.store.with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE inbox_events
                 SET status = 'completed',
                     completed_at_ms = ?1,
                     updated_at_ms = ?1
                 WHERE claim_id = ?2 AND status = 'claimed'",
                params![now_ms, claim_id],
            )
            .map_err(classify_sqlite_error)?;
            Ok(())
        })
    }

    /// Releases an interrupted in-flight `'claimed'` lease back to `'pending'` recovery state
    /// during graceful daemon shutdown so the work is preserved for the next daemon boot.
    pub fn release_claim_for_recovery(
        &self,
        claim_id: &str,
        now_ms: i64,
    ) -> Result<bool, DaemonError> {
        let claim_id = require_non_empty(claim_id, "claim_id")?;
        self.store.with_immediate_tx(|tx| {
            let updated = tx
                .execute(
                    "UPDATE inbox_events
                     SET status = 'pending',
                         claim_id = NULL,
                         claimed_at_ms = NULL,
                         recovered_from_crash = 1,
                         ready_at_ms = MIN(ready_at_ms, ?1),
                         updated_at_ms = ?1
                     WHERE claim_id = ?2 AND status = 'claimed'",
                    params![now_ms, claim_id],
                )
                .map_err(classify_sqlite_error)?;
            Ok(updated > 0)
        })
    }

    /// Transitions any orphaned `'claimed'` leases left over from an abnormal daemon termination
    /// back into `'pending'` recovery state. Returns the number of recovered claims.
    pub fn recover_orphaned_claims(&self, now_ms: i64) -> Result<usize, DaemonError> {
        self.store.with_immediate_tx(|tx| {
            let recovered = tx
                .execute(
                    "UPDATE inbox_events
                     SET status = 'pending',
                         claim_id = NULL,
                         claimed_at_ms = NULL,
                         recovered_from_crash = 1,
                         ready_at_ms = MIN(ready_at_ms, ?1),
                         updated_at_ms = ?1
                     WHERE status = 'claimed'",
                    params![now_ms],
                )
                .map_err(classify_sqlite_error)?;
            Ok(recovered)
        })
    }

    /// Alias for [`Self::recover_orphaned_claims`].
    pub fn recover_running_claims(&self, now_ms: i64) -> Result<usize, DaemonError> {
        self.recover_orphaned_claims(now_ms)
    }

    /// Snapshots `pending`, `claimed`, and `completed` row counts in `inbox_events`.
    pub fn queue_counts(&self) -> Result<crate::InboxQueueCounts, DaemonError> {
        self.store.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT status, COUNT(*) FROM inbox_events GROUP BY status")
                .map_err(classify_sqlite_error)?;
            let mut rows = stmt.query([]).map_err(classify_sqlite_error)?;
            let mut counts = crate::InboxQueueCounts::default();
            while let Some(row) = rows.next().map_err(classify_sqlite_error)? {
                let status: String = row.get(0).map_err(classify_sqlite_error)?;
                let count_i64: i64 = row.get(1).map_err(classify_sqlite_error)?;
                let count = usize::try_from(count_i64).unwrap_or(0);
                match status.as_str() {
                    "pending" => counts.pending = count,
                    "claimed" => counts.claimed = count,
                    "completed" => counts.completed = count,
                    _ => {}
                }
            }
            Ok(counts)
        })
    }
}

#[async_trait]
impl InboxSink for DurableInbox {
    async fn admit(&self, envelope: InboundEnvelope) -> Result<InboxReceipt, InboxAdmitError> {
        match DurableInbox::admit(self, envelope, pi_utils::time::unix_timestamp_ms()) {
            Ok(outcome) => Ok(outcome.to_receipt()),
            Err(DaemonError::InvalidInput(message)) => Err(InboxAdmitError::Rejected(message)),
            Err(error) => Err(InboxAdmitError::Storage(error.to_string())),
        }
    }
}

pub(crate) fn admit_trusted_in_tx(
    tx: &Transaction<'_>,
    mut envelope: InboundEnvelope,
    now_ms: i64,
) -> Result<AdmitOutcome, DaemonError> {
    let channel_id =
        require_non_empty(&envelope.thread.channel_id, "thread.channel_id")?.to_owned();
    let conversation_id =
        require_non_empty(&envelope.thread.conversation_id, "thread.conversation_id")?.to_owned();
    let sender_id =
        require_non_empty(&envelope.sender.external_user_id, "sender.external_user_id")?.to_owned();

    envelope.thread.channel_id = channel_id;
    envelope.thread.conversation_id = conversation_id;
    envelope.sender.external_user_id = sender_id;
    envelope.sender.is_verified_owner = true;
    envelope.received_at_ms.get_or_insert(now_ms);

    let dedupe_key = envelope
        .dedupe_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned);

    persist_authorized_envelope_in_tx(
        tx,
        envelope,
        AccessProfile::owner(),
        dedupe_key.as_deref(),
        now_ms,
    )
}

fn canonical_thread_key(thread: &ThreadKey) -> Result<String, DaemonError> {
    serde_json::to_string(&(
        &thread.channel_id,
        &thread.conversation_id,
        &thread.thread_id,
    ))
    .map_err(|error| {
        DaemonError::FatalStorage(format!("failed to serialize canonical ThreadKey: {error}"))
    })
}

fn lookup_active_dedupe(
    tx: &Transaction<'_>,
    channel_id: &str,
    dedupe_key: &str,
    now_ms: i64,
) -> Result<Option<String>, DaemonError> {
    tx.execute(
        "DELETE FROM inbox_dedupe WHERE expires_at_ms <= ?1",
        params![now_ms],
    )
    .map_err(classify_sqlite_error)?;

    tx.query_row(
        "SELECT receipt_id
         FROM inbox_dedupe
         WHERE channel_id = ?1 AND dedupe_key = ?2 AND expires_at_ms > ?3",
        params![channel_id, dedupe_key, now_ms],
        |row| row.get(0),
    )
    .optional()
    .map_err(classify_sqlite_error)
}

fn record_dedupe_key(
    tx: &Transaction<'_>,
    channel_id: &str,
    dedupe_key: &str,
    receipt_id: &str,
    now_ms: i64,
) -> Result<(), DaemonError> {
    let expires_at_ms = now_ms.saturating_add(DEDUPE_TTL_MS);
    tx.execute(
        "INSERT OR REPLACE INTO inbox_dedupe (
            channel_id, dedupe_key, receipt_id, created_at_ms, expires_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![channel_id, dedupe_key, receipt_id, now_ms, expires_at_ms],
    )
    .map_err(classify_sqlite_error)?;
    Ok(())
}

fn persist_authorized_envelope_in_tx(
    tx: &Transaction<'_>,
    envelope: InboundEnvelope,
    access_profile: AccessProfile,
    dedupe_key: Option<&str>,
    now_ms: i64,
) -> Result<AdmitOutcome, DaemonError> {
    let channel_id = envelope.thread.channel_id.clone();
    if let Some(key) = dedupe_key
        && let Some(existing_receipt_id) = lookup_active_dedupe(tx, &channel_id, key, now_ms)?
    {
        return Ok(AdmitOutcome::Deduplicated {
            receipt_id: existing_receipt_id,
        });
    }

    let thread_key = canonical_thread_key(&envelope.thread)?;
    let coalesce_key = envelope
        .kind
        .coalesce_key()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned);
    let debounce_delay_ms = match envelope.debounce_ms {
        Some(ms) => i64::try_from(ms).unwrap_or(i64::MAX),
        None if coalesce_key.is_some() => DEFAULT_ALERT_COALESCE_WINDOW_MS,
        None => 0,
    };

    let access_profile_json = serde_json::to_string(&access_profile).map_err(|error| {
        DaemonError::FatalStorage(format!("failed to serialize AccessProfile: {error}"))
    })?;

    if let Some(ref ckey) = coalesce_key {
        let existing = tx
            .query_row(
                "SELECT seq, event_id, envelopes_json, ready_at_ms
                 FROM inbox_events
                 WHERE thread_key = ?1
                   AND coalesce_key = ?2
                   AND status = 'pending'
                   AND access_profile_json = ?3
                   AND ?4 <= ready_at_ms
                 ORDER BY seq DESC
                 LIMIT 1",
                params![thread_key, ckey, access_profile_json, now_ms],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(classify_sqlite_error)?;

        if let Some((seq, existing_event_id, existing_envelopes_json, existing_ready_at_ms)) =
            existing
        {
            let mut batch: Vec<InboundEnvelope> = serde_json::from_str(&existing_envelopes_json)
                .map_err(|error| {
                    DaemonError::FatalStorage(format!(
                        "corrupt inbox_events.envelopes_json for {existing_event_id}: {error}"
                    ))
                })?;
            batch.push(envelope);
            let batch_len = batch.len();
            let updated_envelopes_json = serde_json::to_string(&batch).map_err(|error| {
                DaemonError::FatalStorage(format!(
                    "failed to serialize coalesced envelope batch: {error}"
                ))
            })?;

            tx.execute(
                "UPDATE inbox_events
                 SET envelopes_json = ?1,
                     updated_at_ms = ?2
                 WHERE seq = ?3 AND status = 'pending'",
                params![updated_envelopes_json, now_ms, seq],
            )
            .map_err(classify_sqlite_error)?;

            if let Some(key) = dedupe_key {
                record_dedupe_key(tx, &channel_id, key, &existing_event_id, now_ms)?;
            }

            return Ok(AdmitOutcome::Coalesced {
                receipt_id: existing_event_id,
                access_profile,
                batch_len,
                ready_at_ms: existing_ready_at_ms,
            });
        }
    }

    let event_id = Uuid::now_v7().to_string();
    let ready_at_ms = now_ms.saturating_add(debounce_delay_ms);
    let thread_json = serde_json::to_string(&envelope.thread).map_err(|error| {
        DaemonError::FatalStorage(format!("failed to serialize ThreadKey: {error}"))
    })?;
    let envelopes_json = serde_json::to_string(&vec![envelope]).map_err(|error| {
        DaemonError::FatalStorage(format!("failed to serialize InboundEnvelope: {error}"))
    })?;

    tx.execute(
        "INSERT INTO inbox_events (
            event_id, claim_id, thread_key, thread_json, access_profile_json, coalesce_key,
            envelopes_json, status, created_at_ms, updated_at_ms, ready_at_ms,
            claimed_at_ms, completed_at_ms, attempt_count, recovered_from_crash
         ) VALUES (?1, NULL, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?7, ?8, NULL, NULL, 0, 0)",
        params![
            event_id,
            thread_key,
            thread_json,
            access_profile_json,
            coalesce_key,
            envelopes_json,
            now_ms,
            ready_at_ms
        ],
    )
    .map_err(classify_sqlite_error)?;

    if let Some(key) = dedupe_key {
        record_dedupe_key(tx, &channel_id, key, &event_id, now_ms)?;
    }

    Ok(AdmitOutcome::Queued {
        receipt_id: event_id,
        access_profile,
        ready_at_ms,
    })
}
