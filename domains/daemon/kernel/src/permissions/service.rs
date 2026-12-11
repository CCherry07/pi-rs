use std::fmt;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use pi_plugin::channel::{
    ApprovalAction, OutboundActionButton, OutboundButtonStyle, OutboundLevel, ThreadKey,
};
use rusqlite::{OptionalExtension, params};
use serde_json::Value;
use uuid::Uuid;

use super::approval_types::{
    ApprovalGrant, ApprovalResolution, ApprovalStatus, DEFAULT_APPROVAL_GRANT_TTL_MS,
    DEFAULT_PENDING_APPROVAL_TTL_MS, DEFAULT_SESSION_APPROVAL_GRANT_TTL_MS, InlineApprover,
    InlineApproverGuard, InlineApproverRegistry, PendingApproval, RegisteredInlineApprover,
    RulePersister, SESSION_TOOL_WILDCARD_HASH,
};
use super::policy::suggest_allow_rule;
use crate::inbox::pairing::require_non_empty;
use crate::outbox::clean_opt_string;
use crate::storage::classify_sqlite_error;
use crate::{
    DaemonError, DaemonStore, DurableOutbox, OutboxEnqueueRequest, OutboxRecord, OutboxTarget,
    RunOutboxContext,
};

/// SQLite-backed manager for [`PendingApproval`] records, one-time [`ApprovalGrant`] tickets,
/// and live [`InlineApprover`] session bindings.
#[derive(Clone)]
pub struct ApprovalService {
    store: DaemonStore,
    outbox: DurableOutbox,
    pending_ttl_ms: i64,
    grant_ttl_ms: i64,
    inline_approvers: Arc<InlineApproverRegistry>,
    rule_persister: Option<RulePersister>,
}

/// Alias for [`ApprovalService`].
pub type ApprovalStore = ApprovalService;

impl fmt::Debug for ApprovalService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ApprovalService")
            .field("store", &self.store)
            .field("pending_ttl_ms", &self.pending_ttl_ms)
            .field("grant_ttl_ms", &self.grant_ttl_ms)
            .finish_non_exhaustive()
    }
}

impl ApprovalService {
    pub fn new(store: DaemonStore, outbox: DurableOutbox) -> Self {
        Self {
            store,
            outbox,
            pending_ttl_ms: DEFAULT_PENDING_APPROVAL_TTL_MS,
            grant_ttl_ms: DEFAULT_APPROVAL_GRANT_TTL_MS,
            inline_approvers: Arc::new(InlineApproverRegistry::default()),
            rule_persister: None,
        }
    }

    /// Attaches a [`RulePersister`] callback invoked when an owner resolves a pending approval
    /// with [`ApprovalAction::ApproveForSession`] ("Remember Rule").
    pub fn with_rule_persister(mut self, persister: RulePersister) -> Self {
        self.rule_persister = Some(persister);
        self
    }

    pub fn store(&self) -> &DaemonStore {
        &self.store
    }

    pub fn outbox(&self) -> &DurableOutbox {
        &self.outbox
    }

    pub fn with_pending_ttl_ms(mut self, ttl_ms: i64) -> Self {
        self.pending_ttl_ms = ttl_ms.max(1);
        self
    }

    pub fn with_grant_ttl_ms(mut self, ttl_ms: i64) -> Self {
        self.grant_ttl_ms = ttl_ms.max(1);
        self
    }

    pub fn register_inline_approver(
        &self,
        session_id: impl Into<String>,
        approver: Arc<dyn InlineApprover>,
    ) -> InlineApproverGuard {
        let session_id = session_id.into();
        let token = self
            .inline_approvers
            .next_token
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        self.inline_approvers
            .by_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                session_id.clone(),
                RegisteredInlineApprover { token, approver },
            );
        InlineApproverGuard {
            registry: Arc::clone(&self.inline_approvers),
            session_id,
            token,
        }
    }

    pub fn unregister_inline_approver(&self, session_id: &str) {
        self.inline_approvers
            .by_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id);
    }

    pub fn inline_approver(&self, session_id: &str) -> Option<Arc<dyn InlineApprover>> {
        self.inline_approvers
            .by_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .map(|entry| Arc::clone(&entry.approver))
    }

    pub fn get_approval(&self, approval_id: &str) -> Result<Option<PendingApproval>, DaemonError> {
        let approval_id = approval_id.trim();
        if approval_id.is_empty() {
            return Ok(None);
        }
        self.store.with_conn(|conn| {
            conn.query_row(
                "SELECT approval_id, session_id, run_id, tool_call_id, tool_name,
                        canonical_args_json, canonical_args_hash, summary, thread_json,
                        workspace, status, created_at_ms, expires_at_ms,
                        resolved_at_ms, resolved_by, resolution_note
                 FROM pending_approvals
                 WHERE approval_id = ?1",
                params![approval_id],
                |row| Ok(decode_pending_approval_row(row)),
            )
            .optional()
            .map_err(classify_sqlite_error)?
            .transpose()
        })
    }

    pub fn list_pending_approvals(
        &self,
        session_id: Option<&str>,
        now_ms: i64,
    ) -> Result<Vec<PendingApproval>, DaemonError> {
        let session_filter = session_id.map(str::trim).filter(|s| !s.is_empty());
        self.store.with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE pending_approvals
                 SET status = 'expired',
                     resolved_at_ms = COALESCE(resolved_at_ms, ?1)
                 WHERE status = 'pending' AND expires_at_ms <= ?1",
                params![now_ms],
            )
            .map_err(classify_sqlite_error)?;

            query_approvals_in_conn(tx, session_filter, Some(ApprovalStatus::Pending))
        })
    }

    pub fn list_approvals(
        &self,
        session_id: Option<&str>,
    ) -> Result<Vec<PendingApproval>, DaemonError> {
        let session_filter = session_id.map(str::trim).filter(|s| !s.is_empty());
        self.store
            .with_conn(|conn| query_approvals_in_conn(conn, session_filter, None))
    }

    pub fn list_grants_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<ApprovalGrant>, DaemonError> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Ok(Vec::new());
        }
        self.store.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT grant_id, approval_id, session_id, tool_name,
                            canonical_args_hash, created_at_ms, expires_at_ms, consumed_at_ms
                     FROM approval_grants
                     WHERE session_id = ?1
                     ORDER BY seq ASC",
                )
                .map_err(classify_sqlite_error)?;
            let rows = stmt
                .query_map(params![session_id], decode_approval_grant_row)
                .map_err(classify_sqlite_error)?;
            let mut grants = Vec::new();
            for row in rows {
                grants.push(row.map_err(classify_sqlite_error)?);
            }
            Ok(grants)
        })
    }

    pub fn resolve_approval(
        &self,
        approval_id: &str,
        action: ApprovalAction,
        actor_id: &str,
        now_ms: i64,
    ) -> Result<ApprovalResolution, DaemonError> {
        let approval_id = require_non_empty(approval_id, "approval_id")?;
        let actor_id = require_non_empty(actor_id, "actor_id")?;
        if let ApprovalAction::Revise { ref instruction } = action {
            require_non_empty(instruction, "revise.instruction")?;
        }

        enum TxResolveOutcome {
            Resolved(Box<ApprovalResolution>),
            Expired { expires_at_ms: i64 },
        }

        let outcome = self.store.with_immediate_tx(|tx| {
            let existing = tx
                .query_row(
                    "SELECT approval_id, session_id, run_id, tool_call_id, tool_name,
                            canonical_args_json, canonical_args_hash, summary, thread_json,
                            workspace, status, created_at_ms, expires_at_ms,
                            resolved_at_ms, resolved_by, resolution_note
                     FROM pending_approvals
                     WHERE approval_id = ?1",
                    params![approval_id],
                    |row| Ok(decode_pending_approval_row(row)),
                )
                .optional()
                .map_err(classify_sqlite_error)?
                .transpose()?
                .ok_or_else(|| {
                    DaemonError::InvalidInput(format!("unknown approval_id: {approval_id}"))
                })?;

            if existing.status != ApprovalStatus::Pending {
                return Err(DaemonError::InvalidInput(format!(
                    "approval {approval_id} is already {:?}",
                    existing.status
                )));
            }

            if existing.expires_at_ms <= now_ms {
                tx.execute(
                    "UPDATE pending_approvals
                     SET status = 'expired',
                         resolved_at_ms = ?1
                     WHERE approval_id = ?2 AND status = 'pending'",
                    params![now_ms, approval_id],
                )
                .map_err(classify_sqlite_error)?;
                return Ok(TxResolveOutcome::Expired {
                    expires_at_ms: existing.expires_at_ms,
                });
            }

            let (new_status, resolution_note, minted_grant) = resolve_action_in_tx(
                tx,
                &existing,
                &action,
                now_ms,
                self.grant_ttl_ms,
                self.rule_persister.as_ref(),
            )?;

            tx.execute(
                "UPDATE pending_approvals
                 SET status = ?1,
                     resolved_at_ms = ?2,
                     resolved_by = ?3,
                     resolution_note = ?4
                 WHERE approval_id = ?5 AND status = 'pending'",
                params![
                    new_status.as_sql(),
                    now_ms,
                    actor_id,
                    resolution_note,
                    approval_id,
                ],
            )
            .map_err(classify_sqlite_error)?;

            let mut updated = existing;
            updated.status = new_status;
            updated.resolved_at_ms = Some(now_ms);
            updated.resolved_by = Some(actor_id.to_owned());
            updated.resolution_note = resolution_note;

            Ok(TxResolveOutcome::Resolved(Box::new(ApprovalResolution {
                approval: updated,
                grant: minted_grant,
            })))
        })?;

        match outcome {
            TxResolveOutcome::Resolved(resolution) => Ok(*resolution),
            TxResolveOutcome::Expired { expires_at_ms } => Err(DaemonError::InvalidInput(format!(
                "approval {approval_id} expired at {expires_at_ms}"
            ))),
        }
    }

    /// Atomically resolves `approval_id`, enqueues a trusted [`InboundKind::ApprovalDecision`] wake
    /// into `inbox_events`, and records its matching one-time `approval_wake_ticket:<approval_id>`
    /// inside a single `IMMEDIATE` SQLite transaction so no concurrent scheduler tick can ever
    /// claim the wake row before its wake ticket exists in `state.db`.
    pub fn resolve_and_enqueue_ipc_wake<F>(
        &self,
        approval_id: &str,
        action: ApprovalAction,
        actor_id: &str,
        wake_thread_resolver: F,
        now_ms: i64,
    ) -> Result<(ApprovalResolution, Option<String>), DaemonError>
    where
        F: FnOnce(&PendingApproval) -> ThreadKey,
    {
        use pi_plugin::channel::{ChannelPrincipal, InboundEnvelope, InboundKind};

        let approval_id = require_non_empty(approval_id, "approval_id")?;
        let actor_id = require_non_empty(actor_id, "actor_id")?;
        if let ApprovalAction::Revise { ref instruction } = action {
            require_non_empty(instruction, "revise.instruction")?;
        }

        enum TxWakeOutcome {
            ResolvedAndQueued(Box<ApprovalResolution>, Option<String>),
            Expired { expires_at_ms: i64 },
        }

        let outcome = self.store.with_immediate_tx(|tx| {
            let existing = tx
                .query_row(
                    "SELECT approval_id, session_id, run_id, tool_call_id, tool_name,
                            canonical_args_json, canonical_args_hash, summary, thread_json,
                            workspace, status, created_at_ms, expires_at_ms,
                            resolved_at_ms, resolved_by, resolution_note
                     FROM pending_approvals
                     WHERE approval_id = ?1",
                    params![approval_id],
                    |row| Ok(decode_pending_approval_row(row)),
                )
                .optional()
                .map_err(classify_sqlite_error)?
                .transpose()?
                .ok_or_else(|| {
                    DaemonError::InvalidInput(format!("unknown approval_id: {approval_id}"))
                })?;

            if existing.status != ApprovalStatus::Pending {
                return Err(DaemonError::InvalidInput(format!(
                    "approval {approval_id} is already {:?}",
                    existing.status
                )));
            }

            if existing.expires_at_ms <= now_ms {
                tx.execute(
                    "UPDATE pending_approvals
                     SET status = 'expired',
                         resolved_at_ms = ?1
                     WHERE approval_id = ?2 AND status = 'pending'",
                    params![now_ms, approval_id],
                )
                .map_err(classify_sqlite_error)?;
                return Ok(TxWakeOutcome::Expired {
                    expires_at_ms: existing.expires_at_ms,
                });
            }

            let (new_status, resolution_note, minted_grant) = resolve_action_in_tx(
                tx,
                &existing,
                &action,
                now_ms,
                self.grant_ttl_ms,
                self.rule_persister.as_ref(),
            )?;

            tx.execute(
                "UPDATE pending_approvals
                 SET status = ?1,
                     resolved_at_ms = ?2,
                     resolved_by = ?3,
                     resolution_note = ?4
                 WHERE approval_id = ?5 AND status = 'pending'",
                params![
                    new_status.as_sql(),
                    now_ms,
                    actor_id,
                    resolution_note,
                    approval_id,
                ],
            )
            .map_err(classify_sqlite_error)?;

            let mut updated = existing;
            updated.status = new_status;
            updated.resolved_at_ms = Some(now_ms);
            updated.resolved_by = Some(actor_id.to_owned());
            updated.resolution_note = resolution_note;

            let wake_thread = wake_thread_resolver(&updated);
            let envelope = InboundEnvelope::new(
                wake_thread,
                ChannelPrincipal::new(actor_id).with_verified_owner(true),
                InboundKind::ApprovalDecision {
                    approval_id: updated.approval_id.clone(),
                    decision: action,
                    actor_id: actor_id.to_owned(),
                },
            );
            let admit_outcome = crate::inbox::admit_trusted_in_tx(tx, envelope, now_ms)?;
            let wake_receipt_id = admit_outcome.receipt_id().map(str::to_owned);

            if let Some(ref event_id) = wake_receipt_id {
                let meta_key = format!("approval_wake_ticket:{}", updated.approval_id);
                let value_json = serde_json::to_string(event_id)
                    .map_err(|err| DaemonError::FatalStorage(err.to_string()))?;
                tx.execute(
                    "INSERT INTO daemon_meta (key, value_json, updated_at_ms)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET
                         value_json = excluded.value_json,
                         updated_at_ms = excluded.updated_at_ms",
                    params![meta_key, value_json, now_ms],
                )
                .map_err(classify_sqlite_error)?;
            }

            Ok(TxWakeOutcome::ResolvedAndQueued(
                Box::new(ApprovalResolution {
                    approval: updated,
                    grant: minted_grant,
                }),
                wake_receipt_id,
            ))
        })?;

        match outcome {
            TxWakeOutcome::ResolvedAndQueued(res, receipt) => Ok((*res, receipt)),
            TxWakeOutcome::Expired { expires_at_ms } => Err(DaemonError::InvalidInput(format!(
                "approval {approval_id} expired at {expires_at_ms}"
            ))),
        }
    }

    /// Persists a one-time wake ticket binding `approval_id` to the exact `DurableInbox` `event_id`
    /// enqueued after an authenticated `daemon.sock` IPC approval resolution (`pi approve` / `pi reject`).
    pub fn record_ipc_wake_ticket(
        &self,
        approval_id: &str,
        inbox_event_id: &str,
        now_ms: i64,
    ) -> Result<(), DaemonError> {
        let approval_id = require_non_empty(approval_id, "approval_id")?;
        let inbox_event_id = require_non_empty(inbox_event_id, "inbox_event_id")?;
        let meta_key = format!("approval_wake_ticket:{approval_id}");
        let value_json = serde_json::to_string(inbox_event_id)
            .map_err(|err| DaemonError::FatalStorage(err.to_string()))?;
        self.store.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO daemon_meta (key, value_json, updated_at_ms)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET
                     value_json = excluded.value_json,
                     updated_at_ms = excluded.updated_at_ms",
                params![meta_key, value_json, now_ms],
            )
            .map_err(classify_sqlite_error)?;
            Ok(())
        })
    }

    /// Resolves a `Pending` approval for an [`crate::InboxClaim`], or loads its pre-resolved
    /// [`ApprovalResolution`] if and only if the claim matches a persisted IPC wake ticket
    /// (`claim_event_id`) or is re-executing after crash recovery (`recovered_from_crash`).
    pub fn resolve_or_load_for_claim(
        &self,
        approval_id: &str,
        action: ApprovalAction,
        actor_id: &str,
        claim_event_id: &str,
        recovered_from_crash: bool,
        now_ms: i64,
    ) -> Result<ApprovalResolution, DaemonError> {
        let approval_id_trimmed = require_non_empty(approval_id, "approval_id")?;
        if let Some(existing) = self.get_approval(approval_id_trimmed)?
            && existing.status != ApprovalStatus::Pending
        {
            let meta_key = format!("approval_wake_ticket:{approval_id_trimmed}");
            let matched_ticket = self.store.with_immediate_tx(|tx| {
                let raw: Option<String> = tx
                    .query_row(
                        "SELECT value_json FROM daemon_meta WHERE key = ?1",
                        params![meta_key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(classify_sqlite_error)?;
                let ticket_event_id = raw
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<String>(s).ok());
                if ticket_event_id.as_deref() == Some(claim_event_id.trim()) {
                    tx.execute("DELETE FROM daemon_meta WHERE key = ?1", params![meta_key])
                        .map_err(classify_sqlite_error)?;
                    Ok(true)
                } else {
                    Ok(false)
                }
            })?;

            if matched_ticket || recovered_from_crash {
                let grant = self
                    .list_grants_for_session(&existing.session_id)?
                    .into_iter()
                    .find(|g| g.approval_id == existing.approval_id);
                return Ok(ApprovalResolution {
                    approval: existing,
                    grant,
                });
            }
        }
        self.resolve_approval(approval_id, action, actor_id, now_ms)
    }

    pub fn count_available_grants(
        &self,
        session_id: &str,
        tool_name: &str,
        canonical_args_hash: &str,
        now_ms: i64,
    ) -> Result<usize, DaemonError> {
        let session_id = session_id.trim();
        let tool_name = tool_name.trim();
        let canonical_args_hash = canonical_args_hash.trim();
        if session_id.is_empty() || tool_name.is_empty() || canonical_args_hash.is_empty() {
            return Ok(0);
        }
        self.store.with_conn(|conn| {
            let session_wide: i64 = conn
                .query_row(
                    "SELECT COUNT(*)
                     FROM approval_grants
                     WHERE session_id = ?1
                       AND tool_name = ?2
                       AND canonical_args_hash = ?3
                       AND consumed_at_ms IS NULL
                       AND expires_at_ms > ?4",
                    params![session_id, tool_name, SESSION_TOOL_WILDCARD_HASH, now_ms],
                    |row| row.get(0),
                )
                .map_err(classify_sqlite_error)?;
            if session_wide > 0 {
                return Ok(usize::MAX);
            }

            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*)
                     FROM approval_grants
                     WHERE session_id = ?1
                       AND tool_name = ?2
                       AND canonical_args_hash = ?3
                       AND consumed_at_ms IS NULL
                       AND expires_at_ms > ?4",
                    params![session_id, tool_name, canonical_args_hash, now_ms],
                    |row| row.get(0),
                )
                .map_err(classify_sqlite_error)?;
            Ok(usize::try_from(count).unwrap_or(0))
        })
    }

    pub fn consume_matching_grant(
        &self,
        session_id: &str,
        tool_name: &str,
        canonical_args_hash: &str,
        now_ms: i64,
    ) -> Result<Option<ApprovalGrant>, DaemonError> {
        let session_id = session_id.trim();
        let tool_name = tool_name.trim();
        let canonical_args_hash = canonical_args_hash.trim();
        if session_id.is_empty() || tool_name.is_empty() || canonical_args_hash.is_empty() {
            return Ok(None);
        }

        self.store.with_immediate_tx(|tx| {
            // 1. Check for a reusable session-scoped tool grant (`canonical_args_hash == "*"`)
            //    first; never consume it so subsequent calls in the same session remain allowed.
            let session_grant: Option<ApprovalGrant> = tx
                .query_row(
                    "SELECT grant_id, approval_id, session_id, tool_name,
                            canonical_args_hash, created_at_ms, expires_at_ms, consumed_at_ms
                     FROM approval_grants
                     WHERE session_id = ?1
                       AND tool_name = ?2
                       AND canonical_args_hash = ?3
                       AND consumed_at_ms IS NULL
                       AND expires_at_ms > ?4
                     ORDER BY seq ASC
                     LIMIT 1",
                    params![session_id, tool_name, SESSION_TOOL_WILDCARD_HASH, now_ms],
                    decode_approval_grant_row,
                )
                .optional()
                .map_err(classify_sqlite_error)?;
            if let Some(grant) = session_grant {
                return Ok(Some(grant));
            }

            // 2. Fall back to a one-time exact-args grant and consume it atomically.
            let candidate: Option<(i64, ApprovalGrant)> = tx
                .query_row(
                    "SELECT seq, grant_id, approval_id, session_id, tool_name,
                            canonical_args_hash, created_at_ms, expires_at_ms, consumed_at_ms
                     FROM approval_grants
                     WHERE session_id = ?1
                       AND tool_name = ?2
                       AND canonical_args_hash = ?3
                       AND consumed_at_ms IS NULL
                       AND expires_at_ms > ?4
                     ORDER BY seq ASC
                     LIMIT 1",
                    params![session_id, tool_name, canonical_args_hash, now_ms],
                    |row| {
                        let seq: i64 = row.get(0)?;
                        let grant = ApprovalGrant {
                            grant_id: row.get(1)?,
                            approval_id: row.get(2)?,
                            session_id: row.get(3)?,
                            tool_name: row.get(4)?,
                            canonical_args_hash: row.get(5)?,
                            created_at_ms: row.get(6)?,
                            expires_at_ms: row.get(7)?,
                            consumed_at_ms: row.get(8)?,
                        };
                        Ok((seq, grant))
                    },
                )
                .optional()
                .map_err(classify_sqlite_error)?;

            let Some((seq, mut grant)) = candidate else {
                return Ok(None);
            };

            let updated = tx
                .execute(
                    "UPDATE approval_grants
                     SET consumed_at_ms = ?1
                     WHERE seq = ?2 AND consumed_at_ms IS NULL",
                    params![now_ms, seq],
                )
                .map_err(classify_sqlite_error)?;
            if updated == 0 {
                return Ok(None);
            }
            grant.consumed_at_ms = Some(now_ms);
            Ok(Some(grant))
        })
    }

    pub(crate) fn defer_and_enqueue(
        &self,
        params: DeferApprovalParams<'_>,
    ) -> Result<(PendingApproval, OutboxRecord), DaemonError> {
        let DeferApprovalParams {
            session_id,
            run_id,
            tool_call_id,
            tool_name,
            canonical_args_json,
            canonical_args_hash,
            summary,
            run_ctx,
            fallback_target,
            fallback_workspace,
            now_ms,
        } = params;
        let approval_id = Uuid::now_v7().to_string();
        let expires_at_ms = now_ms.saturating_add(self.pending_ttl_ms);

        let effective_target =
            run_ctx.map_or_else(|| fallback_target.clone(), |ctx| ctx.target().clone());
        let thread = match &effective_target {
            OutboxTarget::Thread { thread } => Some(thread.clone()),
            OutboxTarget::DefaultOwner => {
                run_ctx.and_then(RunOutboxContext::source_thread).cloned()
            }
        };
        let workspace = run_ctx
            .and_then(RunOutboxContext::workspace)
            .or(fallback_workspace)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let thread_json = match &thread {
            Some(t) => Some(serde_json::to_string(t).map_err(|error| {
                DaemonError::FatalStorage(format!(
                    "failed to serialize PendingApproval ThreadKey: {error}"
                ))
            })?),
            None => None,
        };

        let pending = PendingApproval {
            approval_id: approval_id.clone(),
            session_id: session_id.to_owned(),
            run_id: run_id.to_owned(),
            tool_call_id: tool_call_id.to_owned(),
            tool_name: tool_name.to_owned(),
            canonical_args_json,
            canonical_args_hash,
            summary,
            thread,
            workspace: workspace.clone(),
            status: ApprovalStatus::Pending,
            created_at_ms: now_ms,
            expires_at_ms,
            resolved_at_ms: None,
            resolved_by: None,
            resolution_note: None,
        };

        self.store.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO pending_approvals (
                    approval_id, session_id, run_id, tool_call_id, tool_name,
                    canonical_args_json, canonical_args_hash, summary, thread_json,
                    workspace, status, created_at_ms, expires_at_ms,
                    resolved_at_ms, resolved_by, resolution_note
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5,
                    ?6, ?7, ?8, ?9,
                    ?10, ?11, ?12, ?13,
                    NULL, NULL, NULL
                 )",
                params![
                    pending.approval_id,
                    pending.session_id,
                    pending.run_id,
                    pending.tool_call_id,
                    pending.tool_name,
                    pending.canonical_args_json,
                    pending.canonical_args_hash,
                    pending.summary,
                    thread_json,
                    pending.workspace,
                    pending.status.as_sql(),
                    pending.created_at_ms,
                    pending.expires_at_ms,
                ],
            )
            .map_err(classify_sqlite_error)?;
            Ok(())
        })?;

        let args_preview = truncate_preview(&pending.canonical_args_json, 800);
        let parsed_args =
            serde_json::from_str::<Value>(&pending.canonical_args_json).unwrap_or(Value::Null);
        let suggested_rule = suggest_allow_rule(&pending.tool_name, &parsed_args);
        let rule_line = suggested_rule
            .as_deref()
            .map(|rule| format!("\n- **Remember rule**: `{rule}`"))
            .unwrap_or_default();
        let body = format!(
            "**Approval Required** (`{}`)\n\n- **Tool**: `{}`\n- **Session**: `{}`\n- **Reason**: {}{}\n\n```json\n{}\n```\n\nApprove with `pi approve {}` or reject with `pi reject {}`.",
            pending.approval_id,
            pending.tool_name,
            pending.session_id,
            pending.summary,
            rule_line,
            args_preview,
            pending.approval_id,
            pending.approval_id,
        );
        let mut actions = vec![OutboundActionButton {
            id: format!("approve:{}", pending.approval_id),
            label: "Approve".to_owned(),
            style: OutboundButtonStyle::Primary,
            approval_id: Some(pending.approval_id.clone()),
            action: Some(ApprovalAction::Approve),
        }];
        if let Some(rule) = suggested_rule {
            actions.push(OutboundActionButton {
                id: format!("approve-session:{}", pending.approval_id),
                label: format!("Always Allow: {rule}"),
                style: OutboundButtonStyle::Secondary,
                approval_id: Some(pending.approval_id.clone()),
                action: Some(ApprovalAction::ApproveForSession),
            });
        }
        actions.push(OutboundActionButton {
            id: format!("reject:{}", pending.approval_id),
            label: "Reject".to_owned(),
            style: OutboundButtonStyle::Danger,
            approval_id: Some(pending.approval_id.clone()),
            action: Some(ApprovalAction::Reject { reason: None }),
        });

        let mut request =
            OutboxEnqueueRequest::new(effective_target, OutboundLevel::ApprovalRequest, body)
                .with_title(format!("Approval required: {}", pending.tool_name))
                .with_approval_id(pending.approval_id.clone())
                .with_actions(actions);
        if let Some(ws) = workspace {
            request = request.with_workspace(ws);
        }

        let enqueue_result = match run_ctx {
            Some(ctx) => self.outbox.enqueue_for_run(ctx, request, now_ms),
            None => self.outbox.enqueue(request, now_ms),
        };

        match enqueue_result {
            Ok(record) => Ok((pending, record)),
            Err(error) => {
                let _ = self.store.with_immediate_tx(|tx| {
                    tx.execute(
                        "DELETE FROM pending_approvals WHERE approval_id = ?1",
                        params![pending.approval_id],
                    )
                    .map_err(classify_sqlite_error)?;
                    Ok(())
                });
                Err(error)
            }
        }
    }
}

pub(crate) struct DeferApprovalParams<'a> {
    pub session_id: &'a str,
    pub run_id: &'a str,
    pub tool_call_id: &'a str,
    pub tool_name: &'a str,
    pub canonical_args_json: String,
    pub canonical_args_hash: String,
    pub summary: String,
    pub run_ctx: Option<&'a RunOutboxContext>,
    pub fallback_target: &'a OutboxTarget,
    pub fallback_workspace: Option<&'a str>,
    pub now_ms: i64,
}

fn resolve_action_in_tx(
    tx: &rusqlite::Transaction<'_>,
    existing: &PendingApproval,
    action: &ApprovalAction,
    now_ms: i64,
    grant_ttl_ms: i64,
    rule_persister: Option<&RulePersister>,
) -> Result<(ApprovalStatus, Option<String>, Option<ApprovalGrant>), DaemonError> {
    match action {
        ApprovalAction::Approve => {
            let grant = ApprovalGrant {
                grant_id: Uuid::now_v7().to_string(),
                approval_id: existing.approval_id.clone(),
                session_id: existing.session_id.clone(),
                tool_name: existing.tool_name.clone(),
                canonical_args_hash: existing.canonical_args_hash.clone(),
                created_at_ms: now_ms,
                expires_at_ms: now_ms.saturating_add(grant_ttl_ms),
                consumed_at_ms: None,
            };
            insert_approval_grant_in_tx(tx, &grant)?;
            Ok((ApprovalStatus::Approved, None, Some(grant)))
        }
        ApprovalAction::ApproveForSession => {
            let parsed_args =
                serde_json::from_str::<Value>(&existing.canonical_args_json).unwrap_or(Value::Null);
            let Some(suggested_rule) = suggest_allow_rule(&existing.tool_name, &parsed_args) else {
                return Err(DaemonError::InvalidInput(format!(
                    "remembering a persistent permission rule is not permitted for `{}` with these arguments; approve this call once instead",
                    existing.tool_name
                )));
            };

            if let Some(persister) = rule_persister {
                persister(&suggested_rule)?;
                let grant = ApprovalGrant {
                    grant_id: Uuid::now_v7().to_string(),
                    approval_id: existing.approval_id.clone(),
                    session_id: existing.session_id.clone(),
                    tool_name: existing.tool_name.clone(),
                    canonical_args_hash: existing.canonical_args_hash.clone(),
                    created_at_ms: now_ms,
                    expires_at_ms: now_ms.saturating_add(grant_ttl_ms),
                    consumed_at_ms: None,
                };
                insert_approval_grant_in_tx(tx, &grant)?;
                return Ok((
                    ApprovalStatus::Approved,
                    Some(format!("remembered rule: {suggested_rule}")),
                    Some(grant),
                ));
            }

            if existing.tool_name == "bash" {
                let grant = ApprovalGrant {
                    grant_id: Uuid::now_v7().to_string(),
                    approval_id: existing.approval_id.clone(),
                    session_id: existing.session_id.clone(),
                    tool_name: existing.tool_name.clone(),
                    canonical_args_hash: existing.canonical_args_hash.clone(),
                    created_at_ms: now_ms,
                    expires_at_ms: now_ms.saturating_add(grant_ttl_ms),
                    consumed_at_ms: None,
                };
                insert_approval_grant_in_tx(tx, &grant)?;
                return Ok((
                    ApprovalStatus::Approved,
                    Some(format!("remembered rule: {suggested_rule}")),
                    Some(grant),
                ));
            }

            let session_ttl_ms = grant_ttl_ms.max(DEFAULT_SESSION_APPROVAL_GRANT_TTL_MS);
            let grant = ApprovalGrant {
                grant_id: Uuid::now_v7().to_string(),
                approval_id: existing.approval_id.clone(),
                session_id: existing.session_id.clone(),
                tool_name: existing.tool_name.clone(),
                canonical_args_hash: SESSION_TOOL_WILDCARD_HASH.to_owned(),
                created_at_ms: now_ms,
                expires_at_ms: now_ms.saturating_add(session_ttl_ms),
                consumed_at_ms: None,
            };
            insert_approval_grant_in_tx(tx, &grant)?;
            Ok((
                ApprovalStatus::Approved,
                Some(format!("session-wide tool grant ({suggested_rule})")),
                Some(grant),
            ))
        }
        ApprovalAction::Reject { reason } => Ok((
            ApprovalStatus::Rejected,
            clean_opt_string(reason.clone()),
            None,
        )),
        ApprovalAction::Revise { instruction } => Ok((
            ApprovalStatus::Revised,
            Some(instruction.trim().to_owned()),
            None,
        )),
    }
}

fn insert_approval_grant_in_tx(
    tx: &rusqlite::Transaction<'_>,
    grant: &ApprovalGrant,
) -> Result<(), DaemonError> {
    tx.execute(
        "INSERT INTO approval_grants (
            grant_id, approval_id, session_id, tool_name,
            canonical_args_hash, created_at_ms, expires_at_ms, consumed_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL)",
        params![
            grant.grant_id,
            grant.approval_id,
            grant.session_id,
            grant.tool_name,
            grant.canonical_args_hash,
            grant.created_at_ms,
            grant.expires_at_ms,
        ],
    )
    .map_err(classify_sqlite_error)?;
    Ok(())
}

fn truncate_preview(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in raw.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn query_approvals_in_conn(
    conn: &rusqlite::Connection,
    session_id: Option<&str>,
    status: Option<ApprovalStatus>,
) -> Result<Vec<PendingApproval>, DaemonError> {
    let mut records = Vec::new();
    match (session_id, status) {
        (Some(sid), Some(st)) => {
            let mut stmt = conn
                .prepare(
                    "SELECT approval_id, session_id, run_id, tool_call_id, tool_name,
                            canonical_args_json, canonical_args_hash, summary, thread_json,
                            workspace, status, created_at_ms, expires_at_ms,
                            resolved_at_ms, resolved_by, resolution_note
                     FROM pending_approvals
                     WHERE session_id = ?1 AND status = ?2
                     ORDER BY created_at_ms ASC, seq ASC",
                )
                .map_err(classify_sqlite_error)?;
            let rows = stmt
                .query_map(params![sid, st.as_sql()], |row| {
                    Ok(decode_pending_approval_row(row))
                })
                .map_err(classify_sqlite_error)?;
            for row in rows {
                records.push(row.map_err(classify_sqlite_error)??);
            }
        }
        (None, Some(st)) => {
            let mut stmt = conn
                .prepare(
                    "SELECT approval_id, session_id, run_id, tool_call_id, tool_name,
                            canonical_args_json, canonical_args_hash, summary, thread_json,
                            workspace, status, created_at_ms, expires_at_ms,
                            resolved_at_ms, resolved_by, resolution_note
                     FROM pending_approvals
                     WHERE status = ?1
                     ORDER BY created_at_ms ASC, seq ASC",
                )
                .map_err(classify_sqlite_error)?;
            let rows = stmt
                .query_map(params![st.as_sql()], |row| {
                    Ok(decode_pending_approval_row(row))
                })
                .map_err(classify_sqlite_error)?;
            for row in rows {
                records.push(row.map_err(classify_sqlite_error)??);
            }
        }
        (Some(sid), None) => {
            let mut stmt = conn
                .prepare(
                    "SELECT approval_id, session_id, run_id, tool_call_id, tool_name,
                            canonical_args_json, canonical_args_hash, summary, thread_json,
                            workspace, status, created_at_ms, expires_at_ms,
                            resolved_at_ms, resolved_by, resolution_note
                     FROM pending_approvals
                     WHERE session_id = ?1
                     ORDER BY seq ASC",
                )
                .map_err(classify_sqlite_error)?;
            let rows = stmt
                .query_map(params![sid], |row| Ok(decode_pending_approval_row(row)))
                .map_err(classify_sqlite_error)?;
            for row in rows {
                records.push(row.map_err(classify_sqlite_error)??);
            }
        }
        (None, None) => {
            let mut stmt = conn
                .prepare(
                    "SELECT approval_id, session_id, run_id, tool_call_id, tool_name,
                            canonical_args_json, canonical_args_hash, summary, thread_json,
                            workspace, status, created_at_ms, expires_at_ms,
                            resolved_at_ms, resolved_by, resolution_note
                     FROM pending_approvals
                     ORDER BY seq ASC",
                )
                .map_err(classify_sqlite_error)?;
            let rows = stmt
                .query_map([], |row| Ok(decode_pending_approval_row(row)))
                .map_err(classify_sqlite_error)?;
            for row in rows {
                records.push(row.map_err(classify_sqlite_error)??);
            }
        }
    }
    Ok(records)
}

fn decode_pending_approval_row(row: &rusqlite::Row<'_>) -> Result<PendingApproval, DaemonError> {
    let thread_json: Option<String> = row.get(8).map_err(classify_sqlite_error)?;
    let thread = match thread_json {
        Some(raw) => Some(serde_json::from_str(&raw).map_err(|error| {
            DaemonError::FatalStorage(format!("corrupt pending_approvals.thread_json: {error}"))
        })?),
        None => None,
    };
    let status_raw: String = row.get(10).map_err(classify_sqlite_error)?;
    let status = ApprovalStatus::from_sql(&status_raw)?;

    Ok(PendingApproval {
        approval_id: row.get(0).map_err(classify_sqlite_error)?,
        session_id: row.get(1).map_err(classify_sqlite_error)?,
        run_id: row.get(2).map_err(classify_sqlite_error)?,
        tool_call_id: row.get(3).map_err(classify_sqlite_error)?,
        tool_name: row.get(4).map_err(classify_sqlite_error)?,
        canonical_args_json: row.get(5).map_err(classify_sqlite_error)?,
        canonical_args_hash: row.get(6).map_err(classify_sqlite_error)?,
        summary: row.get(7).map_err(classify_sqlite_error)?,
        thread,
        workspace: row.get(9).map_err(classify_sqlite_error)?,
        status,
        created_at_ms: row.get(11).map_err(classify_sqlite_error)?,
        expires_at_ms: row.get(12).map_err(classify_sqlite_error)?,
        resolved_at_ms: row.get(13).map_err(classify_sqlite_error)?,
        resolved_by: row.get(14).map_err(classify_sqlite_error)?,
        resolution_note: row.get(15).map_err(classify_sqlite_error)?,
    })
}

fn decode_approval_grant_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApprovalGrant> {
    Ok(ApprovalGrant {
        grant_id: row.get(0)?,
        approval_id: row.get(1)?,
        session_id: row.get(2)?,
        tool_name: row.get(3)?,
        canonical_args_hash: row.get(4)?,
        created_at_ms: row.get(5)?,
        expires_at_ms: row.get(6)?,
        consumed_at_ms: row.get(7)?,
    })
}
