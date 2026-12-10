use async_trait::async_trait;
use pi_plugin::channel::{
    InboundEnvelope, InboundKind, InboxAdmitError, InboxReceipt, InboxSink, ThreadKey,
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::pairing::{
    is_owner_in_conn, is_six_digit_code, oncall_workspace_in_conn, redeem_code_in_tx,
    require_non_empty,
};
use crate::store::classify_sqlite_error;
use crate::{AccessProfile, DaemonError, DaemonStore, PairingService};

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

            let access_profile = if authoritative_owner {
                AccessProfile::owner()
            } else {
                match oncall_workspace_in_conn(tx, &channel_id, &conversation_id)? {
                    Some(workspace) if matches!(envelope.kind, InboundKind::Prompt { .. }) => {
                        AccessProfile::guest_oncall(workspace)
                    }
                    Some(_) => {
                        return Ok(AdmitOutcome::Dropped {
                            reason:
                                "non-owner sender in allowlisted oncall group may only submit prompts"
                                    .to_owned(),
                        });
                    }
                    None => {
                        return Ok(AdmitOutcome::Dropped {
                            reason: "unpaired or unallowlisted non-owner message dropped"
                                .to_owned(),
                        });
                    }
                }
            };

            persist_authorized_envelope_in_tx(
                tx,
                envelope,
                access_profile,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PrivateDaemonDir;
    use pi_plugin::channel::{
        ApprovalAction, ChannelPrincipal, InboundKind, ReplyPolicy, ThreadKey,
    };

    fn prompt_envelope(thread: ThreadKey, sender: ChannelPrincipal, text: &str) -> InboundEnvelope {
        InboundEnvelope::new(
            thread,
            sender,
            InboundKind::Prompt {
                text: text.to_owned(),
                attachments: Vec::new(),
                workspace_hint: None,
                reply_policy: ReplyPolicy::Conversational,
            },
        )
    }

    #[tokio::test]
    async fn inbox_ignores_spoofed_owner_flag_and_drops_unallowlisted_non_owner_messages() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let inbox = DurableInbox::new(store, pairing.clone());

        // 1. Unpaired sender spoofing `is_verified_owner: true` in DM or group is downgraded & dropped.
        let spoofed_sender = ChannelPrincipal::new("user-mallory").with_verified_owner(true);
        let dm_thread = ThreadKey::new("feishu", "dm-mallory");
        let outcome = inbox
            .admit(
                prompt_envelope(dm_thread.clone(), spoofed_sender.clone(), "rm -rf /"),
                1_000,
            )
            .expect("admit spoofed message");
        assert!(
            matches!(outcome, AdmitOutcome::Dropped { .. }),
            "spoofed unpaired sender must be dropped, got: {outcome:?}"
        );
        assert_eq!(
            inbox.claim_next_ready(1_000, 4).expect("claim"),
            None,
            "dropped message must never queue a session run"
        );

        // Also verify via `InboxSink::admit` trait delegation that dropped returns ignored receipt,
        // and malformed empty channel_id maps to `InboxAdmitError::Rejected`.
        let sink_receipt = InboxSink::admit(
            &inbox,
            prompt_envelope(dm_thread, spoofed_sender.clone(), "still spoofed"),
        )
        .await
        .expect("sink admit");
        assert!(sink_receipt.ignored);

        let rejected_err = InboxSink::admit(
            &inbox,
            prompt_envelope(ThreadKey::new("  ", "conv"), spoofed_sender.clone(), "bad"),
        )
        .await
        .expect_err("empty channel_id must be rejected");
        assert!(matches!(rejected_err, InboxAdmitError::Rejected(_)));

        // 2. Issue 6-digit pairing code and intercept pairing message inside `admit`.
        let code = pairing
            .issue_code("feishu", 2_000)
            .expect("issue 6-digit pairing code");
        assert_eq!(code.len(), 6);
        assert!(code.bytes().all(|b| b.is_ascii_digit()));

        let owner_dm = ThreadKey::new("feishu", "dm-alice");
        let pair_outcome = inbox
            .admit(
                prompt_envelope(
                    owner_dm.clone(),
                    ChannelPrincipal::new("user-alice").with_verified_owner(false),
                    &format!("  {code}  "),
                ),
                3_000,
            )
            .expect("admit pairing code message");
        assert!(
            matches!(
                pair_outcome,
                AdmitOutcome::Paired {
                    ref channel_id,
                    ref owner_user_id,
                    ref default_route,
                    ..
                } if channel_id == "feishu" && owner_user_id == "user-alice" && default_route == &owner_dm
            ),
            "active 6-digit code must pair owner, got: {pair_outcome:?}"
        );
        assert!(pairing.is_owner("feishu", "user-alice").expect("is_owner"));
        assert_eq!(
            pairing.default_owner_route().expect("default_owner_route"),
            Some(owner_dm.clone())
        );
        assert_eq!(
            inbox
                .claim_next_ready(3_000, 4)
                .expect("claim after pairing"),
            None,
            "pairing interception must not wake an LLM run"
        );
        assert!(
            !pairing
                .redeem_code(
                    "feishu",
                    "user-mallory",
                    &ThreadKey::new("feishu", "dm-mallory"),
                    &code,
                    3_500,
                )
                .expect("second redeem"),
            "redeemed pairing code must be strictly one-time use"
        );

        // Paired owner is upgraded to verified owner even when adapter passes `is_verified_owner: false`.
        let owner_outcome = inbox
            .admit(
                prompt_envelope(
                    owner_dm.clone(),
                    ChannelPrincipal::new("user-alice").with_verified_owner(false),
                    "check service health",
                ),
                4_000,
            )
            .expect("admit paired owner prompt");
        assert!(matches!(
            owner_outcome,
            AdmitOutcome::Queued {
                access_profile: AccessProfile::Owner {
                    in_isolated_worktree: false,
                    ..
                },
                ..
            }
        ));
        let owner_claim = inbox
            .claim_next_ready(4_000, 4)
            .expect("claim owner")
            .expect("owner claim present");
        assert!(owner_claim.envelopes[0].sender.is_verified_owner);
        inbox
            .complete_claim(&owner_claim.claim_id, 4_100)
            .expect("complete owner claim");

        // 3. After pairing Alice, Mallory spoofing `is_verified_owner: true` in an unallowlisted group is STILL dropped.
        let unallowlisted_group = ThreadKey::new("feishu", "chat-random-group");
        let unallowlisted_outcome = inbox
            .admit(
                prompt_envelope(unallowlisted_group, spoofed_sender.clone(), "@bot help"),
                5_000,
            )
            .expect("admit unallowlisted group");
        assert!(matches!(
            unallowlisted_outcome,
            AdmitOutcome::Dropped { .. }
        ));

        // 4. Allowlist an oncall group -> non-owner `@` prompt is admitted as `GuestOncall` with `is_verified_owner = false`.
        pairing
            .allow_oncall_group("feishu", "chat-payments-oncall", "payments-service")
            .expect("allow oncall group");
        let oncall_thread =
            ThreadKey::thread("feishu", "chat-payments-oncall", "topic-incident-42");
        let guest_outcome = inbox
            .admit(
                prompt_envelope(
                    oncall_thread.clone(),
                    ChannelPrincipal::new("user-colleague").with_verified_owner(true),
                    "@bot why is latency spiking?",
                ),
                6_000,
            )
            .expect("admit allowlisted oncall guest");
        assert_eq!(
            guest_outcome,
            AdmitOutcome::Queued {
                receipt_id: guest_outcome.receipt_id().unwrap().to_owned(),
                access_profile: AccessProfile::GuestOncall {
                    workspace: "payments-service".to_owned(),
                },
                ready_at_ms: 6_000,
            }
        );

        // Non-owner in allowlisted oncall group still cannot submit `ApprovalDecision`!
        let spoofed_approval = InboundEnvelope::new(
            oncall_thread.clone(),
            ChannelPrincipal::new("user-colleague").with_verified_owner(true),
            InboundKind::ApprovalDecision {
                approval_id: "appr-1".to_owned(),
                decision: ApprovalAction::Approve,
                actor_id: "user-colleague".to_owned(),
            },
        );
        let approval_outcome = inbox
            .admit(spoofed_approval, 6_100)
            .expect("admit guest approval");
        assert!(
            matches!(approval_outcome, AdmitOutcome::Dropped { .. }),
            "non-owner must not be allowed to submit ApprovalDecision even in allowlisted group"
        );

        let guest_claim = inbox
            .claim_next_ready(6_100, 4)
            .expect("claim guest")
            .expect("guest claim present");
        assert_eq!(
            guest_claim.access_profile,
            AccessProfile::GuestOncall {
                workspace: "payments-service".to_owned(),
            }
        );
        assert!(
            !guest_claim.envelopes[0].sender.is_verified_owner,
            "spoofed owner flag must be stripped on stored guest envelope"
        );
    }

    #[test]
    fn inbox_dedupes_24h_keys_coalesces_burst_alerts_and_serializes_same_session_claims() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let inbox = DurableInbox::new(store, pairing.clone());

        let owner_dm = ThreadKey::new("webhook", "owner-main");
        let code = pairing.issue_code("webhook", 0).expect("issue code");
        assert!(
            pairing
                .redeem_code("webhook", "owner-1", &owner_dm, &code, 100)
                .expect("redeem code")
        );
        let owner = ChannelPrincipal::new("owner-1");

        // 1. 24-hour `dedupe_key` idempotency window.
        let first_deduped = inbox
            .admit(
                prompt_envelope(owner_dm.clone(), owner.clone(), "ping")
                    .with_dedupe_key("delivery-1"),
                1_000,
            )
            .expect("admit initial delivery-1");
        let first_receipt = first_deduped.receipt_id().unwrap().to_owned();

        let duplicate_within_24h = inbox
            .admit(
                prompt_envelope(owner_dm.clone(), owner.clone(), "ping retry")
                    .with_dedupe_key("delivery-1"),
                1_000 + DEDUPE_TTL_MS - 1,
            )
            .expect("admit duplicate within 24h");
        assert_eq!(
            duplicate_within_24h,
            AdmitOutcome::Deduplicated {
                receipt_id: first_receipt.clone(),
            }
        );
        let dedupe_claim = inbox
            .claim_next_ready(1_000 + DEDUPE_TTL_MS - 1, 4)
            .expect("claim deduped")
            .expect("single claim");
        assert_eq!(dedupe_claim.event_id, first_receipt);
        assert_eq!(
            inbox
                .claim_next_ready(1_000 + DEDUPE_TTL_MS - 1, 4)
                .expect("no duplicate second row"),
            None
        );
        inbox
            .complete_claim(&dedupe_claim.claim_id, 1_000 + DEDUPE_TTL_MS)
            .expect("complete deduped claim");

        // After 24h TTL expires, the same `dedupe_key` is accepted again.
        let after_24h = inbox
            .admit(
                prompt_envelope(owner_dm.clone(), owner.clone(), "ping next day")
                    .with_dedupe_key("delivery-1"),
                1_000 + DEDUPE_TTL_MS + 1,
            )
            .expect("admit after 24h expiry");
        assert!(matches!(after_24h, AdmitOutcome::Queued { .. }));
        let next_day_claim = inbox
            .claim_next_ready(1_000 + DEDUPE_TTL_MS + 1, 4)
            .expect("claim next day")
            .expect("next day claim");
        inbox
            .complete_claim(&next_day_claim.claim_id, 1_000 + DEDUPE_TTL_MS + 2)
            .expect("complete next day claim");

        // 2. 3 `Alert`s sharing `coalesce_key` within 15s fold into 1 `InboxClaim` batch.
        let alert_thread = ThreadKey::new("webhook", "ci-alerts");
        let t0 = 100_000_000;
        let make_alert = |job: &str| {
            InboundEnvelope::new(
                alert_thread.clone(),
                owner.clone(),
                InboundKind::Alert {
                    title: format!("CI job failed: {job}"),
                    body: format!("{job} exited with code 1"),
                    coalesce_key: Some("ci:pi-rs:pr-482".to_owned()),
                    workspace_hint: Some("pi-rs".to_owned()),
                },
            )
        };

        let a1 = inbox.admit(make_alert("lint"), t0).expect("admit alert 1");
        let batch_receipt = a1.receipt_id().unwrap().to_owned();
        assert!(
            matches!(a1, AdmitOutcome::Queued { ready_at_ms, .. } if ready_at_ms == t0 + DEFAULT_ALERT_COALESCE_WINDOW_MS)
        );

        let a2 = inbox
            .admit(make_alert("unit-test"), t0 + 5_000)
            .expect("admit alert 2");
        assert_eq!(
            a2,
            AdmitOutcome::Coalesced {
                receipt_id: batch_receipt.clone(),
                access_profile: AccessProfile::owner(),
                batch_len: 2,
                ready_at_ms: t0 + DEFAULT_ALERT_COALESCE_WINDOW_MS,
            }
        );

        let a3 = inbox
            .admit(make_alert("clippy"), t0 + 12_000)
            .expect("admit alert 3");
        assert_eq!(
            a3,
            AdmitOutcome::Coalesced {
                receipt_id: batch_receipt.clone(),
                access_profile: AccessProfile::owner(),
                batch_len: 3,
                ready_at_ms: t0 + DEFAULT_ALERT_COALESCE_WINDOW_MS,
            }
        );

        // Still inside the 15s debounce window -> not claimable yet.
        assert_eq!(
            inbox
                .claim_next_ready(t0 + DEFAULT_ALERT_COALESCE_WINDOW_MS - 1, 4)
                .expect("before 15s window"),
            None
        );

        // At t0 + 15s -> folds into 1 single InboxClaim batch with all 3 alerts in order!
        let alert_claim = inbox
            .claim_next_ready(t0 + DEFAULT_ALERT_COALESCE_WINDOW_MS, 4)
            .expect("claim coalesced batch")
            .expect("coalesced batch ready");
        assert_eq!(alert_claim.event_id, batch_receipt);
        assert_eq!(alert_claim.coalesce_key.as_deref(), Some("ci:pi-rs:pr-482"));
        assert_eq!(alert_claim.envelopes.len(), 3);
        inbox
            .complete_claim(
                &alert_claim.claim_id,
                t0 + DEFAULT_ALERT_COALESCE_WINDOW_MS + 100,
            )
            .expect("complete alert batch");

        // 3. 2 concurrent `Prompt`s on the same `ThreadKey` yield 1 active claim while
        //    different `ThreadKey`s claim in parallel up to `max_active = 4`.
        //    Also include colon-bearing `conversation_id` vs `thread_id` to prove injective keying.
        let t1 = 200_000_000;
        let thread_a = ThreadKey::new("webhook", "group-dev:topic-a");
        let thread_b = ThreadKey::thread("webhook", "group-dev", "topic-a");
        let thread_c = ThreadKey::thread("webhook", "group-dev", "topic-c");
        let thread_d = ThreadKey::thread("webhook", "group-dev", "topic-d");
        let thread_e = ThreadKey::thread("webhook", "group-dev", "topic-e");

        inbox
            .admit(prompt_envelope(thread_a.clone(), owner.clone(), "a-1"), t1)
            .expect("admit a-1");
        inbox
            .admit(prompt_envelope(thread_a.clone(), owner.clone(), "a-2"), t1)
            .expect("admit a-2");
        inbox
            .admit(prompt_envelope(thread_b.clone(), owner.clone(), "b-1"), t1)
            .expect("admit b-1");
        inbox
            .admit(prompt_envelope(thread_c.clone(), owner.clone(), "c-1"), t1)
            .expect("admit c-1");
        inbox
            .admit(prompt_envelope(thread_d.clone(), owner.clone(), "d-1"), t1)
            .expect("admit d-1");
        inbox
            .admit(prompt_envelope(thread_e.clone(), owner.clone(), "e-1"), t1)
            .expect("admit e-1");

        let claim_1 = inbox
            .claim_next_ready(t1, 4)
            .expect("claim 1")
            .expect("claim 1 some");
        let claim_2 = inbox
            .claim_next_ready(t1, 4)
            .expect("claim 2")
            .expect("claim 2 some");
        let claim_3 = inbox
            .claim_next_ready(t1, 4)
            .expect("claim 3")
            .expect("claim 3 some");
        let claim_4 = inbox
            .claim_next_ready(t1, 4)
            .expect("claim 4")
            .expect("claim 4 some");

        assert_eq!(claim_1.thread, thread_a);
        assert_eq!(claim_2.thread, thread_b);
        assert_eq!(claim_3.thread, thread_c);
        assert_eq!(claim_4.thread, thread_d);
        assert!(
            matches!(
                &claim_1.envelopes[0].kind,
                InboundKind::Prompt { text, .. } if text == "a-1"
            ),
            "first prompt on thread_a must run first"
        );

        // `max_active = 4` ceiling reached -> `thread_e` and `a-2` must wait.
        assert_eq!(inbox.claim_next_ready(t1, 4).expect("claim 5 capped"), None);

        // Even when `thread_b` finishes (active = 3 < 4), `a-2` on `thread_a` MUST NOT start
        // while `claim_1` on `thread_a` is still active; `thread_e` claims the free slot instead!
        inbox
            .complete_claim(&claim_2.claim_id, t1 + 50)
            .expect("complete b-1");
        let claim_5 = inbox
            .claim_next_ready(t1 + 50, 4)
            .expect("claim 5 after b-1")
            .expect("thread_e claims free slot");
        assert_eq!(claim_5.thread, thread_e);

        // Free another slot (`thread_c`): active = 3 < 4, and the ONLY pending item is `a-2` on `thread_a`.
        // Since `claim_1` on `thread_a` is still active, `claim_next_ready` must return `None`!
        inbox
            .complete_claim(&claim_3.claim_id, t1 + 60)
            .expect("complete c-1");
        assert_eq!(
            inbox
                .claim_next_ready(t1 + 60, 4)
                .expect("a-2 still serialized behind a-1"),
            None
        );

        // Once `claim_1` (`a-1`) completes, `a-2` on `thread_a` becomes immediately claimable!
        inbox
            .complete_claim(&claim_1.claim_id, t1 + 70)
            .expect("complete a-1");
        let claim_a2 = inbox
            .claim_next_ready(t1 + 70, 4)
            .expect("claim a-2")
            .expect("a-2 now claimable");
        assert_eq!(claim_a2.thread, thread_a);
        assert!(matches!(
            &claim_a2.envelopes[0].kind,
            InboundKind::Prompt { text, .. } if text == "a-2"
        ));

        // 4. Simulate daemon crash with `claim_4`, `claim_5`, `claim_a2` still active (`claimed`),
        //    then verify `recover_orphaned_claims` transitions all 3 back to ready recovery state.
        let recovered = inbox
            .recover_orphaned_claims(t1 + 500)
            .expect("recover orphaned claims");
        assert_eq!(recovered, 3);

        let reclaimed = inbox
            .claim_next_ready(t1 + 500, 4)
            .expect("reclaim after crash")
            .expect("reclaimed item");
        assert!(reclaimed.recovered_from_crash);
        assert_eq!(reclaimed.attempt_count, 2);
    }

    #[tokio::test]
    async fn concurrent_tasks_claiming_same_thread_never_double_lease() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let inbox = DurableInbox::new(store, pairing);

        let hot_thread = ThreadKey::new("local", "hot-session");
        for idx in 0..8 {
            inbox
                .admit_trusted(
                    prompt_envelope(
                        hot_thread.clone(),
                        ChannelPrincipal::new("owner"),
                        &format!("msg-{idx}"),
                    ),
                    1_000 + idx,
                )
                .expect("admit_trusted");
        }

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let inbox = inbox.clone();
            tasks.push(tokio::spawn(async move {
                inbox.claim_next_ready(2_000, 4).expect("claim_next_ready")
            }));
        }

        let mut claimed = Vec::new();
        for task in tasks {
            if let Some(claim) = task.await.expect("join claim task") {
                claimed.push(claim);
            }
        }
        assert_eq!(
            claimed.len(),
            1,
            "concurrent tasks targeting the same ThreadKey must yield at most 1 active lease"
        );
    }
}
