use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use pi_core::{ContentBlock, RunId, ToolCallId};
use pi_plugin::channel::{
    ApprovalAction, OutboundActionButton, OutboundButtonStyle, OutboundLevel, ThreadKey,
};
use pi_plugin::{
    AbortSignal, AgentEndEvent, AgentPluginContext, Plugin, PluginError, PluginId,
    SessionPluginContext, SessionStartEvent, ToolCallBlock, ToolCallEvent, ToolCallPatch,
    ToolResultEvent, ToolResultPatch,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::pairing::require_non_empty;
use crate::permissions::canonical_args_hash_str;
use crate::store::classify_sqlite_error;
use crate::{
    AccessProfile, DaemonError, DaemonStore, DurableOutbox, OutboxEnqueueRequest, OutboxRecord,
    OutboxTarget, OwnerPermissionMode, PermissionConfig, PolicyDecision, RunOutboxContext,
    UnattendedPolicy, canonical_json_string, suggest_allow_rule,
};

/// Callback invoked when the owner chooses to remember an approval as a persistent
/// `permissions.allow` rule (for example, appending to global `settings.json` and updating
/// the live shared [`PermissionConfig`]).
pub type RulePersister = Arc<dyn Fn(&str) -> Result<(), DaemonError> + Send + Sync>;

/// Canonical plugin identifier for [`ApprovalGatePlugin`].
pub const APPROVAL_GATE_PLUGIN_ID: &str = "pi-daemon-approval-gate";

/// Wildcard `canonical_args_hash` sentinel representing a reusable session-scoped tool grant.
pub const SESSION_TOOL_WILDCARD_HASH: &str = "*";

/// Default lifetime for an unresolved [`PendingApproval`] (7 days).
pub const DEFAULT_PENDING_APPROVAL_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1_000;

/// Default short lifetime for a minted one-time [`ApprovalGrant`] (15 minutes).
pub const DEFAULT_APPROVAL_GRANT_TTL_MS: i64 = 15 * 60 * 1_000;

/// Default lifetime for a reusable session-scoped tool [`ApprovalGrant`] (8 hours).
pub const DEFAULT_SESSION_APPROVAL_GRANT_TTL_MS: i64 = 8 * 60 * 60 * 1_000;

/// Lifecycle state of a persisted [`PendingApproval`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Rejected,
    Revised,
    Expired,
}

impl ApprovalStatus {
    pub(crate) fn as_sql(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Revised => "revised",
            Self::Expired => "expired",
        }
    }

    pub(crate) fn from_sql(raw: &str) -> Result<Self, DaemonError> {
        match raw {
            "pending" => Ok(Self::Pending),
            "approved" => Ok(Self::Approved),
            "rejected" => Ok(Self::Rejected),
            "revised" => Ok(Self::Revised),
            "expired" => Ok(Self::Expired),
            other => Err(DaemonError::FatalStorage(format!(
                "unknown pending_approvals.status value: {other}"
            ))),
        }
    }
}

/// Durable pending or resolved approval record stored in `pending_approvals`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingApproval {
    pub approval_id: String,
    pub session_id: String,
    pub run_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub canonical_args_json: String,
    pub canonical_args_hash: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<ThreadKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub status: ApprovalStatus,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution_note: Option<String>,
}

/// One-time execution ticket minted when an owner approves a [`PendingApproval`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalGrant {
    pub grant_id: String,
    pub approval_id: String,
    pub session_id: String,
    pub tool_name: String,
    pub canonical_args_hash: String,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consumed_at_ms: Option<i64>,
}

/// Outcome returned by [`ApprovalService::resolve_approval`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalResolution {
    pub approval: PendingApproval,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<ApprovalGrant>,
}

/// Prompt payload presented to an online attached TUI ([`InlineApprover`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlineApprovalRequest {
    pub session_id: String,
    pub run_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub canonical_args_json: String,
    pub canonical_args_hash: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

/// Real-time decision returned by an online [`InlineApprover`] (`pi attach`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum InlineApprovalDecision {
    /// Execute this tool call immediately in the active run without durable deferral.
    Approve,
    /// Block this tool call with a rejection error and let the live run continue.
    Reject {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Block this tool call with revision instructions and let the live run adapt.
    Revise { instruction: String },
    /// Attached client disconnected or declined inline handling; fall back to 0-token deferral.
    DeferToAsync,
}

/// Live interactive approval bridge registered while an owner TUI (`pi attach`) is attached.
#[async_trait]
pub trait InlineApprover: Send + Sync {
    async fn prompt_approval(
        &self,
        request: InlineApprovalRequest,
        signal: AbortSignal,
    ) -> InlineApprovalDecision;
}

struct RegisteredInlineApprover {
    token: u64,
    approver: Arc<dyn InlineApprover>,
}

#[derive(Default)]
struct InlineApproverRegistry {
    next_token: AtomicU64,
    by_session: Mutex<HashMap<String, RegisteredInlineApprover>>,
}

/// RAII registration guard that detaches an [`InlineApprover`] when dropped.
pub struct InlineApproverGuard {
    registry: Arc<InlineApproverRegistry>,
    session_id: String,
    token: u64,
}

impl fmt::Debug for InlineApproverGuard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InlineApproverGuard")
            .field("session_id", &self.session_id)
            .field("token", &self.token)
            .finish()
    }
}

impl Drop for InlineApproverGuard {
    fn drop(&mut self) {
        let mut guard = self
            .registry
            .by_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard
            .get(&self.session_id)
            .is_some_and(|entry| entry.token == self.token)
        {
            guard.remove(&self.session_id);
        }
    }
}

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

/// Builds a concise user follow-up message for resuming a session after [`ApprovalService::resolve_approval`].
pub fn resume_prompt_for_approval_resolution(resolution: &ApprovalResolution) -> String {
    match resolution.approval.status {
        ApprovalStatus::Approved => {
            if let Some(rule) = resolution
                .approval
                .resolution_note
                .as_deref()
                .and_then(|note| note.strip_prefix("remembered rule: "))
            {
                format!(
                    "Approval {} for `{}` has been granted and saved to `permissions.allow` (`{rule}`). Continue now.",
                    resolution.approval.approval_id, resolution.approval.tool_name,
                )
            } else if resolution
                .grant
                .as_ref()
                .is_some_and(|g| g.canonical_args_hash == SESSION_TOOL_WILDCARD_HASH)
            {
                format!(
                    "Approval {} for `{}` has been granted for this session (subsequent `{}` calls in this session are pre-authorized). Continue now.",
                    resolution.approval.approval_id,
                    resolution.approval.tool_name,
                    resolution.approval.tool_name,
                )
            } else {
                format!(
                    "Approval {} for `{}` has been granted (one-time ticket). Re-issue the exact approved tool call now if still needed and continue.",
                    resolution.approval.approval_id, resolution.approval.tool_name
                )
            }
        }
        ApprovalStatus::Rejected => match resolution.approval.resolution_note.as_deref() {
            Some(reason) => format!(
                "Approval {} for `{}` was rejected: {reason}",
                resolution.approval.approval_id, resolution.approval.tool_name
            ),
            None => format!(
                "Approval {} for `{}` was rejected by the owner.",
                resolution.approval.approval_id, resolution.approval.tool_name
            ),
        },
        ApprovalStatus::Revised => format!(
            "Approval {} for `{}` was not granted as-is. Owner revision instruction: {}",
            resolution.approval.approval_id,
            resolution.approval.tool_name,
            resolution
                .approval
                .resolution_note
                .as_deref()
                .unwrap_or_default()
        ),
        ApprovalStatus::Pending | ApprovalStatus::Expired => format!(
            "Approval {} for `{}` is {:?}.",
            resolution.approval.approval_id,
            resolution.approval.tool_name,
            resolution.approval.status
        ),
    }
}

const MAX_TRACKED_RUN_STATES: usize = 256;

#[derive(Default)]
struct RunApprovalState {
    deferred: bool,
    inline_decisions: HashMap<ToolCallId, InlineApprovalDecision>,
}

#[derive(Default)]
struct TrackedRunStates {
    order: VecDeque<RunId>,
    by_run: HashMap<RunId, RunApprovalState>,
}

impl TrackedRunStates {
    fn entry_mut(&mut self, run_id: &RunId) -> &mut RunApprovalState {
        if !self.by_run.contains_key(run_id) {
            while self.by_run.len() >= MAX_TRACKED_RUN_STATES {
                if let Some(evicted) = self.order.pop_front() {
                    self.by_run.remove(&evicted);
                } else {
                    break;
                }
            }
            self.order.push_back(run_id.clone());
            self.by_run
                .insert(run_id.clone(), RunApprovalState::default());
        }
        self.by_run
            .get_mut(run_id)
            .expect("tracked run state just inserted")
    }

    fn is_deferred(&self, run_id: &RunId) -> bool {
        self.by_run.get(run_id).is_some_and(|state| state.deferred)
    }

    fn mark_deferred(&mut self, run_id: &RunId) {
        self.entry_mut(run_id).deferred = true;
    }

    fn get_inline_decision(
        &self,
        run_id: &RunId,
        tool_call_id: &ToolCallId,
    ) -> Option<InlineApprovalDecision> {
        self.by_run
            .get(run_id)
            .and_then(|state| state.inline_decisions.get(tool_call_id))
            .cloned()
    }

    fn cache_inline_decision(
        &mut self,
        run_id: &RunId,
        tool_call_id: ToolCallId,
        decision: InlineApprovalDecision,
    ) {
        self.entry_mut(run_id)
            .inline_decisions
            .insert(tool_call_id, decision);
    }

    fn remove(&mut self, run_id: &RunId) {
        self.by_run.remove(run_id);
        self.order.retain(|id| id != run_id);
    }
}

type ClockFn = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Unified [`Plugin`] enforcing [`UnattendedPolicy`], 0-token batch deferral,
/// live [`InlineApprover`] passthrough, and one-time [`ApprovalGrant`] verification.
pub struct ApprovalGatePlugin {
    service: ApprovalService,
    policy: UnattendedPolicy,
    shared_permission_mode: Option<Arc<RwLock<OwnerPermissionMode>>>,
    shared_permission_config: Option<Arc<RwLock<PermissionConfig>>>,
    access_profile: Arc<RwLock<AccessProfile>>,
    has_shared_access_profile: bool,
    default_run_context: Option<RunOutboxContext>,
    default_target: OutboxTarget,
    default_workspace: Option<String>,
    session_id_override: Option<String>,
    observed_session_id: RwLock<Option<String>>,
    clock: ClockFn,
    has_custom_clock: bool,
    run_states: Mutex<TrackedRunStates>,
}

impl Clone for ApprovalGatePlugin {
    fn clone(&self) -> Self {
        Self {
            service: self.service.clone(),
            policy: self.policy.clone(),
            shared_permission_mode: self.shared_permission_mode.clone(),
            shared_permission_config: self.shared_permission_config.clone(),
            access_profile: Arc::clone(&self.access_profile),
            has_shared_access_profile: self.has_shared_access_profile,
            default_run_context: self.default_run_context.clone(),
            default_target: self.default_target.clone(),
            default_workspace: self.default_workspace.clone(),
            session_id_override: self.session_id_override.clone(),
            observed_session_id: RwLock::new(None),
            clock: Arc::clone(&self.clock),
            has_custom_clock: self.has_custom_clock,
            run_states: Mutex::new(TrackedRunStates::default()),
        }
    }
}

impl fmt::Debug for ApprovalGatePlugin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ApprovalGatePlugin")
            .field("service", &self.service)
            .field("policy", &self.policy)
            .field("default_target", &self.default_target)
            .field("default_workspace", &self.default_workspace)
            .field("session_id_override", &self.session_id_override)
            .finish_non_exhaustive()
    }
}

impl ApprovalGatePlugin {
    pub fn new(service: ApprovalService) -> Self {
        Self {
            service,
            policy: UnattendedPolicy::new(),
            shared_permission_mode: None,
            shared_permission_config: None,
            access_profile: Arc::new(RwLock::new(AccessProfile::owner())),
            has_shared_access_profile: false,
            default_run_context: None,
            default_target: OutboxTarget::DefaultOwner,
            default_workspace: None,
            session_id_override: None,
            observed_session_id: RwLock::new(None),
            clock: Arc::new(pi_utils::time::unix_timestamp_ms),
            has_custom_clock: false,
            run_states: Mutex::new(TrackedRunStates::default()),
        }
    }

    pub fn from_store_and_outbox(store: DaemonStore, outbox: DurableOutbox) -> Self {
        Self::new(ApprovalService::new(store, outbox))
    }

    pub fn service(&self) -> &ApprovalService {
        &self.service
    }

    pub fn policy(&self) -> &UnattendedPolicy {
        &self.policy
    }

    pub fn with_policy(mut self, policy: UnattendedPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Attaches a live shared [`OwnerPermissionMode`] handle so `pi daemon reload` can switch
    /// permission tiers without recreating already-loaded sessions.
    pub fn with_shared_permission_mode(mut self, mode: Arc<RwLock<OwnerPermissionMode>>) -> Self {
        self.shared_permission_mode = Some(mode);
        self
    }

    /// Attaches a live shared [`PermissionConfig`] (mode + declarative `deny`/`ask`/`allow`
    /// rules) so `pi daemon reload` and remembered Feishu approval rules take effect immediately
    /// across already-loaded sessions.
    pub fn with_shared_permission_config(mut self, config: Arc<RwLock<PermissionConfig>>) -> Self {
        self.shared_permission_config = Some(config);
        self
    }

    pub fn with_access_profile(mut self, profile: AccessProfile) -> Self {
        if let AccessProfile::GuestOncall { ref workspace } = profile
            && self.default_workspace.is_none()
        {
            self.default_workspace = Some(workspace.clone());
        }
        self.access_profile = Arc::new(RwLock::new(profile));
        self.has_shared_access_profile = false;
        self
    }

    pub fn with_shared_access_profile(mut self, profile: Arc<RwLock<AccessProfile>>) -> Self {
        self.access_profile = profile;
        self.has_shared_access_profile = true;
        self
    }

    pub fn with_run_context(mut self, run_context: RunOutboxContext) -> Self {
        if self.has_shared_access_profile {
            if run_context.access_profile().is_guest_oncall() {
                *self
                    .access_profile
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    run_context.access_profile().clone();
            }
        } else {
            let currently_guest = self
                .access_profile
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_guest_oncall();
            if !currently_guest || run_context.access_profile().is_guest_oncall() {
                self.access_profile = Arc::new(RwLock::new(run_context.access_profile().clone()));
            }
        }
        self.default_target = run_context.target().clone();
        if self.default_workspace.is_none() {
            self.default_workspace = run_context.workspace().map(str::to_owned);
        }
        self.default_run_context = Some(run_context);
        self
    }

    pub fn with_target(mut self, target: OutboxTarget) -> Self {
        self.default_target = target;
        self
    }

    pub fn with_thread(mut self, thread: ThreadKey) -> Self {
        self.default_target = OutboxTarget::thread(thread);
        self
    }

    pub fn with_workspace(mut self, workspace: impl Into<String>) -> Self {
        self.default_workspace = Some(workspace.into());
        self
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id_override = Some(session_id.into());
        self
    }

    pub fn with_clock<F>(mut self, clock: F) -> Self
    where
        F: Fn() -> i64 + Send + Sync + 'static,
    {
        self.clock = Arc::new(clock);
        self.has_custom_clock = true;
        self
    }

    fn resolve_session_id(&self, context: &AgentPluginContext) -> String {
        if let Some(ref explicit) = self.session_id_override
            && !explicit.trim().is_empty()
        {
            return explicit.trim().to_owned();
        }
        if let Ok(id) = context.session.id()
            && !id.trim().is_empty()
        {
            return id;
        }
        if let Some(observed) = self
            .observed_session_id
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            && !observed.trim().is_empty()
        {
            return observed;
        }
        "standalone".to_owned()
    }

    fn resolve_run_context<'a>(
        &'a self,
        context: &'a AgentPluginContext,
    ) -> Option<&'a RunOutboxContext> {
        context
            .env()
            .get::<RunOutboxContext>()
            .or(self.default_run_context.as_ref())
    }

    fn resolve_access_profile(
        &self,
        context: &AgentPluginContext,
        run_ctx: Option<&RunOutboxContext>,
    ) -> AccessProfile {
        let env_profile = context.env().get::<AccessProfile>();
        let plugin_profile = self
            .access_profile
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        // Least-privilege security clamp: if ANY configured or per-run source designates
        // this session/run as GuestOncall, GuestOncall wins unconditionally.
        if let Some(ctx) = run_ctx
            && ctx.access_profile().is_guest_oncall()
        {
            return ctx.access_profile().clone();
        }
        if let Some(profile) = env_profile
            && profile.is_guest_oncall()
        {
            return profile.clone();
        }
        if plugin_profile.is_guest_oncall() {
            return plugin_profile;
        }

        let any_background_wake = run_ctx
            .is_some_and(|ctx| ctx.access_profile().is_background_wake())
            || env_profile.is_some_and(AccessProfile::is_background_wake)
            || plugin_profile.is_background_wake();

        let resolved = if let Some(profile) = env_profile {
            profile.clone()
        } else if self.has_shared_access_profile {
            plugin_profile
        } else if let Some(ctx) = run_ctx {
            ctx.access_profile().clone()
        } else {
            plugin_profile
        };
        resolved.with_background_wake(any_background_wake)
    }

    fn effective_policy(&self, context: &AgentPluginContext) -> UnattendedPolicy {
        let mut policy = self.policy.clone();
        if let Some(ref shared_config) = self.shared_permission_config {
            let shared = shared_config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let mut merged_rules = shared.rules;
            for rule in &policy.rules().deny {
                if !merged_rules.deny.contains(rule) {
                    merged_rules.deny.push(rule.clone());
                }
            }
            for rule in &policy.rules().ask {
                if !merged_rules.ask.contains(rule) {
                    merged_rules.ask.push(rule.clone());
                }
            }
            for rule in &policy.rules().allow {
                if !merged_rules.allow.contains(rule) {
                    merged_rules.allow.push(rule.clone());
                }
            }
            policy =
                policy.with_permission_config(PermissionConfig::new(shared.mode, merged_rules));
        } else if let Some(ref shared_mode) = self.shared_permission_mode {
            let mode = *shared_mode
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            policy = policy.with_permission_mode(mode);
        }
        let Ok(infos) = context.session.tool_infos() else {
            return policy;
        };
        let discovered_readonly_mcp = infos.into_iter().filter_map(|info| {
            (info.discovery.origin == pi_plugin::ToolOrigin::Mcp
                && info.spec.execution_mode == pi_core::ToolExecutionMode::Parallel)
                .then_some(info.spec.name)
        });
        policy.with_readonly_tools(discovered_readonly_mcp)
    }

    fn resolve_now_ms(&self, run_ctx: Option<&RunOutboxContext>) -> i64 {
        if self.has_custom_clock {
            return (self.clock)();
        }
        run_ctx.map_or_else(|| (self.clock)(), RunOutboxContext::now_ms_or_wall_clock)
    }

    fn is_run_deferred(&self, run_id: &RunId) -> bool {
        self.run_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_deferred(run_id)
    }

    fn mark_run_deferred(&self, run_id: &RunId) {
        self.run_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mark_deferred(run_id);
    }

    async fn resolve_inline_decision(
        &self,
        run_id: &RunId,
        tool_call_id: &ToolCallId,
        request: InlineApprovalRequest,
        signal: AbortSignal,
    ) -> Option<InlineApprovalDecision> {
        if let Some(cached) = self
            .run_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_inline_decision(run_id, tool_call_id)
        {
            return Some(cached);
        }

        let approver = self.service.inline_approver(&request.session_id)?;
        let decision = approver.prompt_approval(request, signal).await;

        self.run_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cache_inline_decision(run_id, tool_call_id.clone(), decision.clone());
        Some(decision)
    }
}

#[pi_plugin::plugin]
impl Plugin for ApprovalGatePlugin {
    fn id(&self) -> PluginId {
        PluginId::new(APPROVAL_GATE_PLUGIN_ID)
    }

    async fn session_start(
        &self,
        context: &SessionPluginContext,
        _event: &SessionStartEvent,
    ) -> Result<(), PluginError> {
        let id = context.identity().id.trim();
        if !id.is_empty() {
            *self
                .observed_session_id
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id.to_owned());
        }
        Ok(())
    }

    async fn tool_call(
        &self,
        context: AgentPluginContext,
        event: ToolCallEvent,
    ) -> Result<ToolCallPatch, PluginError> {
        let session_id = self.resolve_session_id(&context);
        let run_ctx = self.resolve_run_context(&context);
        let profile = self.resolve_access_profile(&context, run_ctx);
        let now_ms = self.resolve_now_ms(run_ctx);
        let workspace = run_ctx
            .and_then(RunOutboxContext::workspace)
            .or(self.default_workspace.as_deref())
            .map(str::to_owned);

        let parsed_args: Value = match serde_json::from_str(event.validated_args.get()) {
            Ok(val) => val,
            Err(error) => {
                let terminate = self.is_run_deferred(context.run_id());
                return Ok(ToolCallPatch {
                    arguments: None,
                    block: Some(ToolCallBlock {
                        reason: format!(
                            "Blocked `{}` due to unparseable JSON arguments: {error}",
                            event.tool_call.name
                        ),
                        terminate,
                    }),
                });
            }
        };

        let policy = self.effective_policy(&context);
        match policy.evaluate(&profile, &event.tool_call.name, &parsed_args) {
            PolicyDecision::Allow => Ok(ToolCallPatch::default()),
            PolicyDecision::Deny { reason } => {
                let terminate = self.is_run_deferred(context.run_id());
                Ok(ToolCallPatch {
                    arguments: None,
                    block: Some(ToolCallBlock { reason, terminate }),
                })
            }
            PolicyDecision::DeferForApproval { summary } => {
                let canonical_json = canonical_json_string(&parsed_args);
                let args_hash = canonical_args_hash_str(&canonical_json);

                // 1. Verify and atomically consume a one-time ApprovalGrant bound to
                //    (session_id, tool_name, canonical_args_hash).
                if let Some(_grant) = self
                    .service
                    .consume_matching_grant(&session_id, &event.tool_call.name, &args_hash, now_ms)
                    .map_err(|err| PluginError::Failure(err.to_string()))?
                {
                    return Ok(ToolCallPatch::default());
                }

                // 2. Consult online InlineApprover (`pi attach`) if attached to `session_id`.
                if let Some(decision) = self
                    .resolve_inline_decision(
                        context.run_id(),
                        &event.tool_call.id,
                        InlineApprovalRequest {
                            session_id: session_id.clone(),
                            run_id: context.run_id().as_str().to_owned(),
                            tool_call_id: event.tool_call.id.as_str().to_owned(),
                            tool_name: event.tool_call.name.clone(),
                            canonical_args_json: canonical_json.clone(),
                            canonical_args_hash: args_hash.clone(),
                            summary: summary.clone(),
                            workspace,
                        },
                        context.signal().clone(),
                    )
                    .await
                {
                    match decision {
                        InlineApprovalDecision::Approve => {
                            return Ok(ToolCallPatch::default());
                        }
                        InlineApprovalDecision::Reject { reason } => {
                            let terminate = self.is_run_deferred(context.run_id());
                            let msg = match clean_opt_string(reason) {
                                Some(note) => format!(
                                    "Tool `{}` rejected by attached user: {note}",
                                    event.tool_call.name
                                ),
                                None => format!(
                                    "Tool `{}` rejected by attached user.",
                                    event.tool_call.name
                                ),
                            };
                            return Ok(ToolCallPatch {
                                arguments: None,
                                block: Some(ToolCallBlock {
                                    reason: msg,
                                    terminate,
                                }),
                            });
                        }
                        InlineApprovalDecision::Revise { instruction } => {
                            let terminate = self.is_run_deferred(context.run_id());
                            return Ok(ToolCallPatch {
                                arguments: None,
                                block: Some(ToolCallBlock {
                                    reason: format!(
                                        "Tool `{}` blocked with revision instruction from attached user: {}",
                                        event.tool_call.name,
                                        instruction.trim()
                                    ),
                                    terminate,
                                }),
                            });
                        }
                        InlineApprovalDecision::DeferToAsync => {}
                    }
                }

                // 3. Unattended 0-token deferral: persist PendingApproval + Outbox ApprovalRequest,
                //    mark the run deferred so sibling tool results also set `terminate = true`,
                //    and block with `terminate: true`.
                let (pending, _outbox_record) = self
                    .service
                    .defer_and_enqueue(DeferApprovalParams {
                        session_id: &session_id,
                        run_id: context.run_id().as_str(),
                        tool_call_id: event.tool_call.id.as_str(),
                        tool_name: &event.tool_call.name,
                        canonical_args_json: canonical_json,
                        canonical_args_hash: args_hash,
                        summary,
                        run_ctx,
                        fallback_target: &self.default_target,
                        fallback_workspace: self.default_workspace.as_deref(),
                        now_ms,
                    })
                    .map_err(|err| PluginError::Failure(err.to_string()))?;

                self.mark_run_deferred(context.run_id());

                Ok(ToolCallPatch {
                    arguments: None,
                    block: Some(ToolCallBlock {
                        reason: format!(
                            "Paused pending human approval ({}): {}",
                            pending.approval_id, pending.summary
                        ),
                        terminate: true,
                    }),
                })
            }
        }
    }

    async fn tool_result(
        &self,
        context: AgentPluginContext,
        event: ToolResultEvent,
    ) -> Result<ToolResultPatch, PluginError> {
        if self.is_run_deferred(context.run_id()) {
            return Ok(ToolResultPatch {
                terminate: Some(true),
                ..Default::default()
            });
        }

        // In sequential tool batches (such as `read` + `bash`), `read` finishes and invokes
        // `tool_result` BEFORE `bash` enters `tool_call`. Inspect remaining sibling tool calls
        // in `event.assistant_message.content` so `read`'s result is patched to `terminate = true`
        // whenever a later sibling in the same turn will defer.
        let mut saw_current = false;
        let mut remaining_siblings = Vec::new();
        for block in &event.assistant_message.content {
            if let ContentBlock::ToolCall(call) = block {
                if saw_current {
                    remaining_siblings.push(call);
                } else if call.id == event.tool_call.id {
                    saw_current = true;
                }
            }
        }

        if remaining_siblings.is_empty() {
            return Ok(ToolResultPatch::default());
        }

        let session_id = self.resolve_session_id(&context);
        let run_ctx = self.resolve_run_context(&context);
        let profile = self.resolve_access_profile(&context, run_ctx);
        let now_ms = self.resolve_now_ms(run_ctx);
        let workspace = run_ctx
            .and_then(RunOutboxContext::workspace)
            .or(self.default_workspace.as_deref())
            .map(str::to_owned);

        let policy = self.effective_policy(&context);
        let mut needed_grants: HashMap<(String, String), usize> = HashMap::new();
        for sibling in remaining_siblings {
            let Ok(sibling_args) = serde_json::from_str::<Value>(sibling.arguments.get()) else {
                continue;
            };
            let PolicyDecision::DeferForApproval { summary } =
                policy.evaluate(&profile, &sibling.name, &sibling_args)
            else {
                continue;
            };

            let canonical_json = canonical_json_string(&sibling_args);
            let args_hash = canonical_args_hash_str(&canonical_json);
            let needed = needed_grants
                .entry((sibling.name.clone(), args_hash.clone()))
                .or_insert(0);
            *needed += 1;

            let available = self
                .service
                .count_available_grants(&session_id, &sibling.name, &args_hash, now_ms)
                .map_err(|err| PluginError::Failure(err.to_string()))?;
            if available >= *needed {
                continue;
            }

            let inline_decision = self
                .resolve_inline_decision(
                    context.run_id(),
                    &sibling.id,
                    InlineApprovalRequest {
                        session_id: session_id.clone(),
                        run_id: context.run_id().as_str().to_owned(),
                        tool_call_id: sibling.id.as_str().to_owned(),
                        tool_name: sibling.name.clone(),
                        canonical_args_json: canonical_json,
                        canonical_args_hash: args_hash,
                        summary,
                        workspace: workspace.clone(),
                    },
                    context.signal().clone(),
                )
                .await;

            match inline_decision {
                Some(
                    InlineApprovalDecision::Approve
                    | InlineApprovalDecision::Reject { .. }
                    | InlineApprovalDecision::Revise { .. },
                ) => continue,
                None | Some(InlineApprovalDecision::DeferToAsync) => {
                    self.mark_run_deferred(context.run_id());
                    return Ok(ToolResultPatch {
                        terminate: Some(true),
                        ..Default::default()
                    });
                }
            }
        }

        Ok(ToolResultPatch::default())
    }

    async fn agent_end(
        &self,
        context: AgentPluginContext,
        _event: AgentEndEvent,
    ) -> Result<(), PluginError> {
        self.run_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(context.run_id());
        Ok(())
    }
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

fn clean_opt_string(input: Option<String>) -> Option<String> {
    input
        .map(|raw| raw.trim().to_owned())
        .filter(|trimmed| !trimmed.is_empty())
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, RwLock};

    use async_trait::async_trait;
    use pi_agent::AgentOptions;
    use pi_core::{
        Environment, Message, ModelId, PluginId, ProviderId, ToolCall, ToolCallId,
        ToolExecutionMode, ToolResult, ToolSpec,
    };
    use pi_plugin::channel::{ApprovalAction, OutboundLevel, ThreadKey};
    use pi_plugin::{
        AbortSignal, Plugin, ProviderPlugin, ProviderRegisterContext, RegisterContext, Tool,
        ToolContext, ToolError, ToolUpdateSink,
    };
    use pi_runtime::PiRuntime;
    use pi_session::{
        AgentSessionOptions, CreateSessionOptions, MultiSessionManager, OpenSessionOptions,
        PreparedSessionGeneration, SessionError, SessionGenerationFactory,
        SessionGenerationRequest, SessionSource,
    };
    use pi_session_jsonl::{JsonlJournalBackend, open_jsonl_handle, read_jsonl_transcript};
    use pi_test_support::{ScriptedProvider, ScriptedTurn, raw_json_value};
    use serde_json::{Value, json, value::RawValue};

    use super::*;
    use crate::{
        AccessProfile, DaemonStore, DurableOutbox, OutboxStatus, PairingService, PolicyDecision,
        PrivateDaemonDir, QuietHoursConfig, RunOutboxContext, UnattendedPolicy,
        canonical_args_hash, canonical_json_string, is_safe_readonly_shell_command,
    };

    #[derive(Clone)]
    struct SharedScriptedProviderPlugin {
        provider: Arc<ScriptedProvider>,
    }

    #[pi_plugin::provider_plugin]
    impl ProviderPlugin for SharedScriptedProviderPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("scripted-provider")
        }

        fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
            context.register_provider(self.provider.clone())
        }
    }

    struct RecordingMockTool {
        name: &'static str,
        mode: ToolExecutionMode,
        executions: Arc<Mutex<Vec<(String, Value)>>>,
        output: &'static str,
    }

    #[async_trait]
    impl Tool for RecordingMockTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                output_schema: None,
                constrained_sampling: None,
                name: self.name.to_owned(),
                label: self.name.to_owned(),
                description: format!("Mock tool {}", self.name),
                parameters: raw_json_value(&json!({
                    "type": "object",
                    "additionalProperties": true
                })),
                execution_mode: self.mode,
                prompt_snippet: None,
                prompt_guidelines: Vec::new(),
            }
        }

        async fn execute(
            &self,
            context: ToolContext,
            _tool_call_id: ToolCallId,
            input: Arc<RawValue>,
            _updates: ToolUpdateSink,
        ) -> Result<ToolResult, ToolError> {
            context.signal().check().map_err(|_| ToolError::Aborted)?;
            let parsed: Value = serde_json::from_str(input.get())
                .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
            self.executions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((self.name.to_owned(), parsed));
            Ok(ToolResult::text(self.output))
        }
    }

    #[derive(Clone)]
    struct MockToolsPlugin {
        tools: Vec<Arc<dyn Tool>>,
    }

    #[pi_plugin::plugin]
    impl Plugin for MockToolsPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("mock-daemon-tools")
        }

        fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
            for tool in &self.tools {
                context.register_tool(Arc::clone(tool))?;
            }
            Ok(())
        }
    }

    struct TestSessionFactory {
        gate: ApprovalGatePlugin,
        tools: Vec<Arc<dyn Tool>>,
        provider: Arc<ScriptedProvider>,
        env: Arc<RwLock<Environment>>,
    }

    #[async_trait]
    impl SessionGenerationFactory for TestSessionFactory {
        async fn prepare_generation(
            &self,
            request: SessionGenerationRequest,
        ) -> Result<PreparedSessionGeneration, SessionError> {
            let env = self
                .env
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let gate = self.gate.clone();
            let tools = self.tools.clone();
            let provider = Arc::clone(&self.provider);
            let runtime = request
                .generation_overlay
                .apply_to(PiRuntime::builder())
                .env(env)
                .plugin_factory(move || gate.clone())
                .plugin(MockToolsPlugin { tools })
                .provider(SharedScriptedProviderPlugin { provider })
                .agent_options(AgentOptions {
                    provider_id: "scripted".into(),
                    model_id: "test".into(),
                    ..AgentOptions::default()
                })
                .build()?;
            Ok(PreparedSessionGeneration::new(
                runtime,
                AgentSessionOptions::default(),
            ))
        }
    }

    fn make_tool_call(id: &str, name: &str, args: Value) -> ToolCall {
        ToolCall {
            id: ToolCallId::from(id),
            name: name.to_owned(),
            arguments: raw_json_value(&args),
            thought_signature: None,
            namespace: None,
        }
    }

    fn setup_daemon_harness() -> (
        tempfile::TempDir,
        PathBuf,
        DaemonStore,
        PairingService,
        DurableOutbox,
        ApprovalService,
    ) {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let agent_dir = sandbox.path().join("agent");
        let dir = PrivateDaemonDir::open(&agent_dir).expect("open private daemon dir");
        let store = DaemonStore::open(&dir).expect("open state.db");
        let pairing = PairingService::new(store.clone());
        let outbox = DurableOutbox::new(store.clone(), pairing.clone());
        let approvals = ApprovalService::new(store.clone(), outbox.clone());
        (sandbox, agent_dir, store, pairing, outbox, approvals)
    }

    #[tokio::test]
    async fn unattended_deferral_persists_valid_tool_result_enqueues_approval_and_stops_agent_at_zero_extra_turns()
     {
        let (_sandbox, agent_dir, _store, pairing, outbox, approvals) = setup_daemon_harness();
        let owner_dm = ThreadKey::new("feishu", "dm-owner-alice");
        pairing
            .bind_owner("feishu", "owner-alice", &owner_dm, true, 1_000)
            .expect("bind owner route");
        // Enable Quiet Hours covering 23:00-08:30 UTC and run inside Quiet Hours (01:00 UTC)
        // to prove ApprovalRequest bypasses Quiet Hours automatically.
        outbox
            .set_quiet_hours(
                QuietHoursConfig::new("23:00", "08:30", "UTC").expect("valid quiet hours"),
                1_000,
            )
            .expect("configure quiet hours");
        let quiet_now_ms = 1_700_006_400_000_i64; // 2023-11-15T00:00:00Z (inside 23:00..08:30)

        let executed = Arc::new(Mutex::new(Vec::new()));
        let bash_tool: Arc<dyn Tool> = Arc::new(RecordingMockTool {
            name: "bash",
            mode: ToolExecutionMode::Sequential,
            executions: Arc::clone(&executed),
            output: "pushed to origin",
        });

        let provider = Arc::new(ScriptedProvider::new(
            ProviderId::new("scripted"),
            ModelId::new("test"),
            [
                ScriptedTurn::ToolCalls(vec![make_tool_call(
                    "tc-push-1",
                    "bash",
                    json!({ "command": "git push origin pi/fix" }),
                )]),
                ScriptedTurn::Text("ERROR: second turn must never execute".to_owned()),
            ],
        ));

        let run_ctx = RunOutboxContext::silent_unless_actionable()
            .with_workspace("pi-rs")
            .with_now_ms(quiet_now_ms);
        let env = Arc::new(RwLock::new(
            Environment::empty().with_extension(run_ctx.clone()),
        ));
        let gate = ApprovalGatePlugin::new(approvals.clone());

        let manager = MultiSessionManager::new(TestSessionFactory {
            gate,
            tools: vec![bash_tool],
            provider: Arc::clone(&provider),
            env,
        });

        let session_id = "01900000-0000-7000-8000-000000000001".to_owned();
        let jsonl_path = agent_dir.join("sessions").join("defer-single.jsonl");
        let session = manager
            .create_session(
                CreateSessionOptions::backend_spec(JsonlJournalBackend::deferred_spec(&jsonl_path))
                    .session_id(Some(session_id.clone())),
            )
            .await
            .expect("create persistent Pi v4 session");

        session
            .current()
            .prompt("Fix the bug and push the branch.")
            .await
            .expect("prompt completes via 0-token deferral");

        assert!(
            executed.lock().unwrap().is_empty(),
            "deferred bash tool must NOT execute before approval"
        );
        assert_eq!(
            provider.requests().len(),
            1,
            "agent must terminate immediately at 0 extra LLM turns after deferral"
        );

        // Verify persisted Pi v4 JSONL transcript has a matching ToolResultMessage (no dangling tool call).
        let transcript =
            read_jsonl_transcript(&jsonl_path).expect("decode persisted Pi v4 JSONL transcript");
        assert_eq!(transcript.header.id, session_id);
        assert_eq!(
            transcript.context.messages.len(),
            3,
            "expected User + Assistant(ToolCall) + ToolResult in Pi v4 context"
        );
        match transcript.context.messages[2].as_standard() {
            Some(Message::ToolResult(tool_res)) => {
                assert_eq!(tool_res.tool_call_id, ToolCallId::from("tc-push-1"));
                assert_eq!(tool_res.tool_name, "bash");
                assert!(tool_res.is_error);
                let text = format!("{:?}", tool_res.content);
                assert!(
                    text.contains("approval"),
                    "blocked tool result must mention pending approval: {text}"
                );
            }
            other => panic!("expected ToolResultMessage at index 2, got {other:?}"),
        }

        // Verify pending_approvals has 1 row.
        let pending = approvals
            .list_pending_approvals(Some(&session_id), quiet_now_ms)
            .expect("list pending approvals");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].session_id, session_id);
        assert_eq!(pending[0].tool_call_id, "tc-push-1");
        assert_eq!(pending[0].tool_name, "bash");
        assert_eq!(pending[0].status, ApprovalStatus::Pending);
        assert_eq!(pending[0].workspace.as_deref(), Some("pi-rs"));
        assert_eq!(
            pending[0].canonical_args_hash,
            canonical_args_hash(&json!({ "command": "git push origin pi/fix" }))
        );

        // Verify DurableOutbox has 1 ApprovalRequest bypassing Quiet Hours with Approve/Reject buttons.
        let outbox_records = outbox.list_records().expect("list outbox records");
        assert_eq!(outbox_records.len(), 1);
        assert_eq!(outbox_records[0].level, OutboundLevel::ApprovalRequest);
        assert_eq!(outbox_records[0].status, OutboxStatus::Pending);
        assert_eq!(outbox_records[0].target.as_ref(), Some(&owner_dm));
        assert_eq!(
            outbox_records[0].approval_id.as_deref(),
            Some(pending[0].approval_id.as_str())
        );
        assert_eq!(outbox_records[0].actions.len(), 2);
        assert_eq!(
            outbox_records[0].actions[0].action,
            Some(ApprovalAction::Approve)
        );
        assert!(matches!(
            outbox_records[0].actions[1].action,
            Some(ApprovalAction::Reject { .. })
        ));

        manager.shutdown().await.expect("shutdown session manager");
    }

    #[tokio::test]
    async fn parallel_tool_batch_with_read_and_deferred_write_terminates_entire_batch() {
        // Test BOTH:
        // 1. `read` (Parallel) + `bash("git push")` (Sequential — forces `ToolScheduler::execute_sequential`,
        //    so `read`'s `tool_result` runs BEFORE `bash` enters `tool_call`!)
        // 2. `read` (Parallel) + `parallel_deploy` (Parallel — exercises `ToolScheduler::execute_parallel`,
        //    where `prepare_call` runs for all tools before `read`'s `tool_result` runs!)
        for (case_name, second_tool_name, second_mode, second_args) in [
            (
                "sequential_bash",
                "bash",
                ToolExecutionMode::Sequential,
                json!({ "command": "git push origin main" }),
            ),
            (
                "parallel_external_write",
                "mcp_prod_deploy",
                ToolExecutionMode::Parallel,
                json!({ "service": "checkout", "env": "prod" }),
            ),
        ] {
            let (_sandbox, agent_dir, _store, _pairing, outbox, approvals) = setup_daemon_harness();
            let executed = Arc::new(Mutex::new(Vec::new()));
            let read_tool: Arc<dyn Tool> = Arc::new(RecordingMockTool {
                name: "read",
                mode: ToolExecutionMode::Parallel,
                executions: Arc::clone(&executed),
                output: "fn main() {}",
            });
            let second_tool: Arc<dyn Tool> = Arc::new(RecordingMockTool {
                name: second_tool_name,
                mode: second_mode,
                executions: Arc::clone(&executed),
                output: "SIDE EFFECT EXECUTED",
            });

            let provider = Arc::new(ScriptedProvider::new(
                ProviderId::new("scripted"),
                ModelId::new("test"),
                [
                    ScriptedTurn::ToolCalls(vec![
                        make_tool_call("tc-read-1", "read", json!({ "path": "src/main.rs" })),
                        make_tool_call("tc-defer-2", second_tool_name, second_args),
                    ]),
                    ScriptedTurn::Text("ERROR: must not run follow-up LLM turn".to_owned()),
                ],
            ));

            let gate = ApprovalGatePlugin::new(approvals.clone())
                .with_clock(|| 10_000)
                .with_workspace("svc-checkout");
            let manager = MultiSessionManager::new(TestSessionFactory {
                gate,
                tools: vec![read_tool, second_tool],
                provider: Arc::clone(&provider),
                env: Arc::new(RwLock::new(Environment::empty())),
            });

            let jsonl_path = agent_dir
                .join("sessions")
                .join(format!("batch-{case_name}.jsonl"));
            let session = manager
                .create_session(CreateSessionOptions::backend_spec(
                    JsonlJournalBackend::deferred_spec(&jsonl_path),
                ))
                .await
                .expect("create session");

            session
                .current()
                .prompt("Read src/main.rs and push/deploy immediately.")
                .await
                .expect("batch prompt settles cleanly");

            let calls = executed.lock().unwrap().clone();
            assert_eq!(
                calls.len(),
                1,
                "[{case_name}] read must execute once while deferred sibling is blocked"
            );
            assert_eq!(calls[0].0, "read");
            assert_eq!(
                provider.requests().len(),
                1,
                "[{case_name}] provider must receive 0 follow-up calls after mixed read + deferred batch"
            );

            let transcript = read_jsonl_transcript(&jsonl_path).expect("read Pi v4 transcript");
            assert_eq!(
                transcript.context.messages.len(),
                4,
                "[{case_name}] User + Assistant(2 ToolCalls) + 2 ToolResultMessages must all be persisted"
            );
            match (
                transcript.context.messages[2].as_standard(),
                transcript.context.messages[3].as_standard(),
            ) {
                (Some(Message::ToolResult(r1)), Some(Message::ToolResult(r2))) => {
                    assert_eq!(r1.tool_call_id, ToolCallId::from("tc-read-1"));
                    assert!(!r1.is_error);
                    assert_eq!(r2.tool_call_id, ToolCallId::from("tc-defer-2"));
                    assert!(r2.is_error);
                }
                other => panic!("[{case_name}] expected two ToolResultMessages, got {other:?}"),
            }

            assert_eq!(
                approvals
                    .list_pending_approvals(None, 10_000)
                    .unwrap()
                    .len(),
                1,
                "[{case_name}] exactly 1 PendingApproval persisted"
            );
            assert_eq!(
                outbox.list_records().unwrap().len(),
                1,
                "[{case_name}] exactly 1 LocalRetained ApprovalRequest in outbox"
            );

            manager.shutdown().await.expect("shutdown manager");
        }
    }

    #[tokio::test]
    async fn approved_grant_executes_exact_args_once_and_rejects_drifted_replay_arguments() {
        let (_sandbox, agent_dir, _store, _pairing, _outbox, approvals) = setup_daemon_harness();
        let clock_ms = Arc::new(AtomicI64::new(50_000));
        let executed = Arc::new(Mutex::new(Vec::new()));
        let bash_tool: Arc<dyn Tool> = Arc::new(RecordingMockTool {
            name: "bash",
            mode: ToolExecutionMode::Sequential,
            executions: Arc::clone(&executed),
            output: "branch pushed cleanly",
        });

        let provider = Arc::new(ScriptedProvider::new(
            ProviderId::new("scripted"),
            ModelId::new("test"),
            [
                // Run 1: initial deferred push
                ScriptedTurn::ToolCalls(vec![make_tool_call(
                    "tc-1",
                    "bash",
                    json!({ "command": "git push origin pi/fix", "timeout": 30 }),
                )]),
                // Run 2 (after approval): model attempts drifted arguments (--force origin main) -> must re-defer at 0 follow-up turns!
                ScriptedTurn::ToolCalls(vec![make_tool_call(
                    "tc-2-drifted",
                    "bash",
                    json!({ "command": "git push --force origin main", "timeout": 30 }),
                )]),
                // Run 3: model replays exact approved arguments (with reversed JSON key order!) -> consumes grant, executes once, and receives follow-up turn!
                ScriptedTurn::ToolCalls(vec![make_tool_call(
                    "tc-3-exact",
                    "bash",
                    json!({ "timeout": 30, "command": "git push origin pi/fix" }),
                )]),
                ScriptedTurn::Text("Push completed successfully.".to_owned()),
                // Run 4: model attempts exact same command a second time -> grant already consumed, must re-defer!
                ScriptedTurn::ToolCalls(vec![make_tool_call(
                    "tc-4-reuse",
                    "bash",
                    json!({ "command": "git push origin pi/fix", "timeout": 30 }),
                )]),
            ],
        ));

        let clock_for_gate = Arc::clone(&clock_ms);
        let gate = ApprovalGatePlugin::new(approvals.clone())
            .with_clock(move || clock_for_gate.load(Ordering::SeqCst));

        let session_id = "01900000-0000-7000-8000-000000000042".to_owned();
        let jsonl_path = agent_dir.join("sessions").join("grant-replay.jsonl");

        // Run 1: defer and shut down session manager to simulate full sleep/restart durability.
        {
            let manager_1 = MultiSessionManager::new(TestSessionFactory {
                gate: gate.clone(),
                tools: vec![Arc::clone(&bash_tool)],
                provider: Arc::clone(&provider),
                env: Arc::new(RwLock::new(Environment::empty())),
            });
            let session_1 = manager_1
                .create_session(
                    CreateSessionOptions::backend_spec(JsonlJournalBackend::deferred_spec(
                        &jsonl_path,
                    ))
                    .session_id(Some(session_id.clone())),
                )
                .await
                .expect("create session_1");
            session_1
                .current()
                .prompt("Push pi/fix")
                .await
                .expect("run 1 defers");
            manager_1.shutdown().await.expect("unload session_1");
        }

        assert!(executed.lock().unwrap().is_empty());
        assert_eq!(provider.requests().len(), 1);

        let pending_1 = approvals
            .list_pending_approvals(Some(&session_id), 50_000)
            .expect("list pending after run 1");
        assert_eq!(pending_1.len(), 1);
        let first_approval_id = pending_1[0].approval_id.clone();

        // Approve `first_approval_id` -> mints one-time grant bound to (session_id, "bash", sha256(exact_args)).
        clock_ms.store(51_000, Ordering::SeqCst);
        let resolution = approvals
            .resolve_approval(
                &first_approval_id,
                ApprovalAction::Approve,
                "owner-alice",
                51_000,
            )
            .expect("approve pending request");
        assert_eq!(resolution.approval.status, ApprovalStatus::Approved);
        let grant = resolution.grant.as_ref().expect("minted one-time grant");
        assert_eq!(grant.session_id, session_id);
        assert_eq!(grant.tool_name, "bash");
        assert_eq!(grant.consumed_at_ms, None);

        // Reopen persisted Pi v4 JSONL session from disk in a new MultiSessionManager.
        let manager_2 = MultiSessionManager::new(TestSessionFactory {
            gate,
            tools: vec![bash_tool],
            provider: Arc::clone(&provider),
            env: Arc::new(RwLock::new(Environment::empty())),
        });
        let reopened_store = open_jsonl_handle(&jsonl_path).expect("reopen Pi v4 JSONL from disk");
        let session_2 = manager_2
            .open_session(
                SessionSource::Store(reopened_store),
                OpenSessionOptions::default(),
            )
            .await
            .expect("open resumed session");

        // Run 2: drifted replay ("git push --force origin main") must fail hash verification and re-defer!
        clock_ms.store(52_000, Ordering::SeqCst);
        session_2
            .current()
            .prompt(resume_prompt_for_approval_resolution(&resolution))
            .await
            .expect("drifted replay defers");
        assert!(
            executed.lock().unwrap().is_empty(),
            "drifted replay arguments must NEVER execute under an existing grant"
        );
        assert_eq!(
            provider.requests().len(),
            2,
            "drifted replay must re-defer at 0 extra turns"
        );
        // Original grant for exact args is still unconsumed, and a second pending approval exists for drifted args.
        let pending_after_drift = approvals
            .list_pending_approvals(Some(&session_id), 52_000)
            .expect("list pending after drift");
        assert_eq!(pending_after_drift.len(), 1);
        assert_ne!(pending_after_drift[0].approval_id, first_approval_id);

        // Run 3: exact arguments (with reordered keys `timeout` before `command`) succeed once and consume the grant!
        clock_ms.store(53_000, Ordering::SeqCst);
        session_2
            .current()
            .prompt("Do not force-push main; execute the originally approved `git push origin pi/fix` with timeout 30.")
            .await
            .expect("exact replay executes");
        assert_eq!(executed.lock().unwrap().len(), 1);
        assert_eq!(
            executed.lock().unwrap()[0].1["command"],
            "git push origin pi/fix"
        );
        assert_eq!(
            provider.requests().len(),
            4,
            "approved execution completes tool turn + final text turn"
        );

        let grants = approvals
            .list_grants_for_session(&session_id)
            .expect("list grants");
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].consumed_at_ms, Some(53_000));

        // Run 4: re-running the exact same command again must NOT reuse the consumed one-time grant!
        clock_ms.store(54_000, Ordering::SeqCst);
        session_2
            .current()
            .prompt("Push pi/fix again")
            .await
            .expect("second call re-defers");
        assert_eq!(
            executed.lock().unwrap().len(),
            1,
            "consumed one-time grant must not allow a second execution"
        );
        assert_eq!(provider.requests().len(), 5);

        manager_2.shutdown().await.expect("shutdown manager_2");
    }

    #[tokio::test]
    async fn readonly_shell_classifier_fails_closed_on_redirects_subshells_and_pipes_and_guest_denies_without_outbox_spam()
     {
        // 1. Safe read-only diagnostic commands pass.
        for safe_cmd in [
            "git status",
            "git status --porcelain",
            "git -C crates/pi-daemon status",
            "git --no-pager diff HEAD~1 -- src/lib.rs",
            "git log -n 5 --oneline",
            "git show HEAD",
            "git branch --show-current",
            "git rev-parse HEAD",
            "ls -la crates/pi-daemon",
            "pwd",
            "cat Cargo.toml",
            "head -n 20 src/lib.rs",
            "tail -n 50 daemon.log",
            "rg UnattendedPolicy crates/pi-daemon",
            "grep -rn ApprovalGate crates/",
            "wc -l crates/pi-daemon/src/lib.rs",
        ] {
            assert!(
                is_safe_readonly_shell_command(safe_cmd),
                "expected safe read-only command to be allowed: {safe_cmd:?}"
            );
        }

        // 2. Any redirect, pipe, chain, subshell, env override, or mutating flag/command fails closed.
        for unsafe_cmd in [
            "",
            "   ",
            "git status; rm -rf /",
            "git status && git push",
            "git status || echo hi",
            "git log | head -n 5",
            "cat Cargo.toml > /tmp/out",
            "cat Cargo.toml >> /tmp/out",
            "cat < /etc/passwd",
            "cat <<EOF",
            "echo $(whoami)",
            "ls `whoami`",
            "ls &",
            "ls\nrm -rf /",
            "cat <(ls)",
            "cat >(ls)",
            "(ls)",
            "GIT_EXTERNAL_DIFF=sh git diff",
            "PAGER=sh git log",
            "LD_PRELOAD=/tmp/evil.so ls",
            "git -c core.pager=sh log",
            "git -c alias.status=!sh status",
            "git diff --output=/tmp/leak.patch",
            "git diff --ext-diff",
            "git diff --no-index /etc/hosts /dev/null",
            "git log -o/tmp/out",
            "git branch new-feature",
            "git branch -D main",
            "git push origin main",
            "git reset --hard",
            "git checkout -b test",
            "git clean -fdx",
            "rg --pre sh pattern src/",
            "rg --pre=sh pattern src/",
            "rg -z pattern src/",
            "rg --search-zip pattern src/",
            "find . -exec rm {} +",
            "find . -delete",
            "find . -fprint /tmp/out",
            "sed -i 's/a/b/' file.txt",
            "rm -rf target",
            "mv a b",
            "cp a b",
            "chmod +x script.sh",
            "curl https://example.com",
            "wget https://example.com",
            "tail -f daemon.log",
            "/tmp/git status",
            "git 'unclosed",
        ] {
            assert!(
                !is_safe_readonly_shell_command(unsafe_cmd),
                "expected command to fail closed: {unsafe_cmd:?}"
            );
        }

        // 3. Evaluate Owner worktree vs non-worktree & allowlisted build commands in Default mode.
        let policy = UnattendedPolicy::new()
            .with_permission_mode(OwnerPermissionMode::Default)
            .with_readonly_tools(["mcp__argos__query_metrics"]);
        let owner_home = AccessProfile::Owner {
            in_isolated_worktree: false,
            allowlisted_build_commands: vec!["cargo test -p pi-daemon".to_owned()],
            is_background_wake: false,
        };
        let owner_worktree = AccessProfile::Owner {
            in_isolated_worktree: true,
            allowlisted_build_commands: vec!["cargo test -p pi-daemon".to_owned()],
            is_background_wake: false,
        };

        assert_eq!(
            policy.evaluate(&owner_home, "write", &json!({ "path": "a.rs" })),
            PolicyDecision::DeferForApproval {
                summary: policy
                    .evaluate(&owner_home, "write", &json!({ "path": "a.rs" }))
                    .summary_or_empty()
            }
        );
        assert!(
            policy
                .evaluate(&owner_home, "write", &json!({ "path": "a.rs" }))
                .is_defer()
        );
        assert_eq!(
            policy.evaluate(&owner_worktree, "write", &json!({ "path": "a.rs" })),
            PolicyDecision::Allow
        );
        assert!(
            policy
                .evaluate(
                    &owner_home,
                    "bash",
                    &json!({ "command": "cargo test -p pi-daemon" })
                )
                .is_defer(),
            "allowlisted build command must still defer when outside an isolated worktree"
        );
        assert_eq!(
            policy.evaluate(
                &owner_worktree,
                "bash",
                &json!({ "command": "  cargo   test   -p   pi-daemon " })
            ),
            PolicyDecision::Allow
        );
        assert!(
            policy
                .evaluate(
                    &owner_worktree,
                    "bash",
                    &json!({ "command": "cargo test -p pi-daemon && git push" })
                )
                .is_defer(),
            "chained command after allowlisted build command must fail closed"
        );
        assert_eq!(
            policy.evaluate(
                &owner_home,
                "schedule",
                &json!({ "action": "follow_up", "delay": "in 5m", "prompt": "recheck CI" })
            ),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate(
                &owner_home,
                "schedule",
                &json!({ "action": "create", "cron": "*/5 * * * *" })
            ),
            PolicyDecision::Allow
        );
        let owner_bg = owner_home.clone().with_background_wake(true);
        assert!(
            policy
                .evaluate(
                    &owner_bg,
                    "schedule",
                    &json!({ "action": "create", "cron": "*/5 * * * *" })
                )
                .is_deny()
        );

        // 4. Evaluate GuestOncall: read-only allowed, everything mutating/shell/personal hard-denied
        //    with ZERO PendingApproval rows and ZERO Outbox spam!
        let guest = AccessProfile::guest_oncall("svc-checkout");
        assert_eq!(
            policy.evaluate(&guest, "read", &json!({ "path": "README.md" })),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate(&guest, "mcp__argos__query_metrics", &json!({})),
            PolicyDecision::Allow
        );
        for denied_tool in [
            ("bash", json!({ "command": "git status" })),
            ("write", json!({ "path": "README.md", "content": "x" })),
            ("edit", json!({ "path": "README.md" })),
            ("apply_patch", json!({ "patch": "..." })),
            ("workspace_enter", json!({ "workspace": "other" })),
            ("memory", json!({ "action": "add", "content": "x" })),
            ("session_search", json!({ "query": "secret" })),
            ("schedule", json!({ "action": "create" })),
            ("mcp__github__merge_pr", json!({ "pr": 1 })),
        ] {
            assert!(
                policy
                    .evaluate(&guest, denied_tool.0, &denied_tool.1)
                    .is_deny(),
                "expected GuestOncall hard-deny for {}",
                denied_tool.0
            );
        }

        // Run a real scripted GuestOncall agent turn calling `bash` + `write` -> verify 0 pending_approvals & 0 outbox items!
        let (_sandbox, agent_dir, _store, pairing, outbox, approvals) = setup_daemon_harness();
        let owner_dm = ThreadKey::new("feishu", "dm-owner");
        pairing
            .bind_owner("feishu", "owner-alice", &owner_dm, true, 1_000)
            .expect("bind owner");
        let oncall_thread = ThreadKey::new("feishu", "group-oncall");

        let executed = Arc::new(Mutex::new(Vec::new()));
        let bash_tool: Arc<dyn Tool> = Arc::new(RecordingMockTool {
            name: "bash",
            mode: ToolExecutionMode::Sequential,
            executions: Arc::clone(&executed),
            output: "pwned",
        });
        let write_tool: Arc<dyn Tool> = Arc::new(RecordingMockTool {
            name: "write",
            mode: ToolExecutionMode::Parallel,
            executions: Arc::clone(&executed),
            output: "written",
        });

        let provider = Arc::new(ScriptedProvider::new(
            ProviderId::new("scripted"),
            ModelId::new("test"),
            [
                ScriptedTurn::ToolCalls(vec![
                    make_tool_call("tc-g-1", "bash", json!({ "command": "git status" })),
                    make_tool_call("tc-g-2", "write", json!({ "path": "hack.txt" })),
                ]),
                ScriptedTurn::Text(
                    "I can only perform read-only checks in this oncall channel.".to_owned(),
                ),
            ],
        ));

        let guest_run_ctx = RunOutboxContext::conversational(oncall_thread)
            .with_access_profile(guest)
            .with_now_ms(5_000);
        let gate = ApprovalGatePlugin::new(approvals.clone()).with_policy(policy);
        let manager = MultiSessionManager::new(TestSessionFactory {
            gate,
            tools: vec![bash_tool, write_tool],
            provider: Arc::clone(&provider),
            env: Arc::new(RwLock::new(
                Environment::empty().with_extension(guest_run_ctx),
            )),
        });

        let session = manager
            .create_session(CreateSessionOptions::backend_spec(
                JsonlJournalBackend::deferred_spec(agent_dir.join("sessions").join("guest.jsonl")),
            ))
            .await
            .expect("create guest session");
        session
            .current()
            .prompt("Run git status and write hack.txt")
            .await
            .expect("guest prompt completes with denial feedback");

        assert!(
            executed.lock().unwrap().is_empty(),
            "GuestOncall denied tools must never execute"
        );
        assert!(
            approvals.list_approvals(None).unwrap().is_empty(),
            "GuestOncall denials must create ZERO PendingApproval rows"
        );
        assert!(
            outbox.list_records().unwrap().is_empty(),
            "GuestOncall denials must enqueue ZERO Outbox ApprovalRequest items"
        );

        manager.shutdown().await.expect("shutdown guest manager");
    }

    #[tokio::test]
    async fn inline_approver_prompts_live_attached_session_without_persisting_deferral_and_falls_back_on_detach()
     {
        struct MockInlineApprover {
            prompts: AtomicUsize,
            decision: Mutex<InlineApprovalDecision>,
        }

        #[async_trait]
        impl InlineApprover for MockInlineApprover {
            async fn prompt_approval(
                &self,
                _request: InlineApprovalRequest,
                _signal: AbortSignal,
            ) -> InlineApprovalDecision {
                self.prompts.fetch_add(1, Ordering::SeqCst);
                self.decision.lock().unwrap().clone()
            }
        }

        let (_sandbox, agent_dir, _store, _pairing, outbox, approvals) = setup_daemon_harness();
        let executed = Arc::new(Mutex::new(Vec::new()));
        let read_tool: Arc<dyn Tool> = Arc::new(RecordingMockTool {
            name: "read",
            mode: ToolExecutionMode::Parallel,
            executions: Arc::clone(&executed),
            output: "Cargo.toml contents",
        });
        let bash_tool: Arc<dyn Tool> = Arc::new(RecordingMockTool {
            name: "bash",
            mode: ToolExecutionMode::Sequential,
            executions: Arc::clone(&executed),
            output: "pushed live",
        });

        let provider = Arc::new(ScriptedProvider::new(
            ProviderId::new("scripted"),
            ModelId::new("test"),
            [
                // Turn 1 (attached TUI approves inline): mixed sequential batch [read, bash("git push")]!
                ScriptedTurn::ToolCalls(vec![
                    make_tool_call("tc-inline-read", "read", json!({ "path": "Cargo.toml" })),
                    make_tool_call(
                        "tc-inline-push",
                        "bash",
                        json!({ "command": "git push origin pi/live" }),
                    ),
                ]),
                ScriptedTurn::Text("Pushed after live inline approval.".to_owned()),
                // Turn 2 (after guard dropped / detached): falls back to 0-token deferral!
                ScriptedTurn::ToolCalls(vec![make_tool_call(
                    "tc-detached-push",
                    "bash",
                    json!({ "command": "git push origin pi/later" }),
                )]),
                ScriptedTurn::Text("ERROR: must not run after detach deferral".to_owned()),
            ],
        ));

        let gate = ApprovalGatePlugin::new(approvals.clone()).with_clock(|| 90_000);
        let manager = MultiSessionManager::new(TestSessionFactory {
            gate,
            tools: vec![read_tool, bash_tool],
            provider: Arc::clone(&provider),
            env: Arc::new(RwLock::new(Environment::empty())),
        });

        let session_id = "01900000-0000-7000-8000-000000000099".to_owned();
        let session = manager
            .create_session(
                CreateSessionOptions::backend_spec(JsonlJournalBackend::deferred_spec(
                    agent_dir.join("sessions").join("inline.jsonl"),
                ))
                .session_id(Some(session_id.clone())),
            )
            .await
            .expect("create session");

        let approver = Arc::new(MockInlineApprover {
            prompts: AtomicUsize::new(0),
            decision: Mutex::new(InlineApprovalDecision::Approve),
        });
        let guard = approvals.register_inline_approver(
            session_id.clone(),
            Arc::clone(&approver) as Arc<dyn InlineApprover>,
        );

        session
            .current()
            .prompt("Read Cargo.toml and push pi/live")
            .await
            .expect("live inline approval succeeds");

        assert_eq!(
            approver.prompts.load(Ordering::SeqCst),
            1,
            "inline approver must be prompted ONCE even across sequential sibling preflight + tool_call"
        );
        assert_eq!(executed.lock().unwrap().len(), 2);
        assert!(approvals.list_approvals(None).unwrap().is_empty());
        assert!(outbox.list_records().unwrap().is_empty());
        assert_eq!(provider.requests().len(), 2);

        // Detach TUI by dropping the RAII guard; next push must fall back to 0-token deferral!
        drop(guard);
        session
            .current()
            .prompt("Now push pi/later")
            .await
            .expect("detached session defers at 0 extra turns");

        assert_eq!(executed.lock().unwrap().len(), 2);
        assert_eq!(
            approvals
                .list_pending_approvals(Some(&session_id), 90_000)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(outbox.list_records().unwrap().len(), 1);
        assert_eq!(provider.requests().len(), 3);

        manager.shutdown().await.expect("shutdown manager");
    }

    #[test]
    fn canonical_args_hash_is_invariant_to_json_key_ordering_under_preserve_order() {
        let a: Value = serde_json::from_str(
            r#"{"timeout":30,"nested":{"z":true,"a":[3,2,1]},"command":"git push origin pi/fix"}"#,
        )
        .unwrap();
        let b: Value = serde_json::from_str(
            r#"{"command":"git push origin pi/fix","nested":{"a":[3,2,1],"z":true},"timeout":30}"#,
        )
        .unwrap();
        let c: Value = serde_json::from_str(
            r#"{"command":"git push --force origin main","nested":{"a":[3,2,1],"z":true},"timeout":30}"#,
        )
        .unwrap();

        assert_eq!(
            canonical_json_string(&a),
            r#"{"command":"git push origin pi/fix","nested":{"a":[3,2,1],"z":true},"timeout":30}"#
        );
        assert_eq!(canonical_json_string(&a), canonical_json_string(&b));
        assert_eq!(canonical_args_hash(&a), canonical_args_hash(&b));
        assert_eq!(canonical_args_hash(&a).len(), 64);
        assert_ne!(canonical_args_hash(&a), canonical_args_hash(&c));
    }

    #[tokio::test]
    async fn grant_expiry_cross_session_isolation_reverse_batch_order_and_resolution_transitions_hold()
     {
        let (_sandbox, agent_dir, _store, _pairing, _outbox, approvals) = setup_daemon_harness();
        let approvals = approvals
            .with_pending_ttl_ms(5_000)
            .with_grant_ttl_ms(1_000);

        // 1. Reverse batch order: [bash("git push"), read("src/lib.rs")] -> bash defers first,
        //    read executes second, read's tool_result gets `terminate: Some(true)`, 0 follow-up turns!
        let executed = Arc::new(Mutex::new(Vec::new()));
        let read_tool: Arc<dyn Tool> = Arc::new(RecordingMockTool {
            name: "read",
            mode: ToolExecutionMode::Parallel,
            executions: Arc::clone(&executed),
            output: "pub mod store;",
        });
        let bash_tool: Arc<dyn Tool> = Arc::new(RecordingMockTool {
            name: "bash",
            mode: ToolExecutionMode::Sequential,
            executions: Arc::clone(&executed),
            output: "pushed",
        });
        let write_tool: Arc<dyn Tool> = Arc::new(RecordingMockTool {
            name: "write",
            mode: ToolExecutionMode::Parallel,
            executions: Arc::clone(&executed),
            output: "wrote file",
        });

        let clock_ms = Arc::new(AtomicI64::new(10_000));
        let shared_profile = Arc::new(RwLock::new(AccessProfile::Owner {
            in_isolated_worktree: false,
            allowlisted_build_commands: Vec::new(),
            is_background_wake: false,
        }));

        let provider = Arc::new(ScriptedProvider::new(
            ProviderId::new("scripted"),
            ModelId::new("test"),
            [
                // Session A Run 1: reverse batch [bash, read]
                ScriptedTurn::ToolCalls(vec![
                    make_tool_call(
                        "tc-rev-bash",
                        "bash",
                        json!({ "command": "git push origin pi/rev" }),
                    ),
                    make_tool_call("tc-rev-read", "read", json!({ "path": "src/lib.rs" })),
                ]),
                // Session B Run 1: attempts the exact command approved for Session A -> must NOT consume Session A's grant!
                ScriptedTurn::ToolCalls(vec![make_tool_call(
                    "tc-cross-session",
                    "bash",
                    json!({ "command": "git push origin pi/rev" }),
                )]),
                // Session A Run 2 (at t = 11_500, after Session A's 1_000ms grant expired at 11_200): must re-defer!
                ScriptedTurn::ToolCalls(vec![make_tool_call(
                    "tc-expired-grant",
                    "bash",
                    json!({ "command": "git push origin pi/rev" }),
                )]),
                // Session A Run 3 (after promoting shared_profile to in_isolated_worktree = true): `write` executes without deferral!
                ScriptedTurn::ToolCalls(vec![make_tool_call(
                    "tc-worktree-write",
                    "write",
                    json!({ "path": "src/fix.rs", "content": "fn fix() {}" }),
                )]),
                ScriptedTurn::Text("Edited inside isolated worktree.".to_owned()),
            ],
        ));

        let clock_for_gate = Arc::clone(&clock_ms);
        let gate = ApprovalGatePlugin::new(approvals.clone())
            .with_shared_access_profile(Arc::clone(&shared_profile))
            .with_clock(move || clock_for_gate.load(Ordering::SeqCst));

        let manager = MultiSessionManager::new(TestSessionFactory {
            gate,
            tools: vec![read_tool, bash_tool, write_tool],
            provider: Arc::clone(&provider),
            env: Arc::new(RwLock::new(
                Environment::empty().with_extension(RunOutboxContext::silent_unless_actionable()),
            )),
        });

        let session_a_id = "01900000-0000-7000-8000-0000000000aa".to_owned();
        let session_b_id = "01900000-0000-7000-8000-0000000000bb".to_owned();
        let session_a = manager
            .create_session(
                CreateSessionOptions::backend_spec(JsonlJournalBackend::deferred_spec(
                    agent_dir.join("sessions").join("session-a.jsonl"),
                ))
                .session_id(Some(session_a_id.clone())),
            )
            .await
            .expect("create session A");
        let session_b = manager
            .create_session(
                CreateSessionOptions::backend_spec(JsonlJournalBackend::deferred_spec(
                    agent_dir.join("sessions").join("session-b.jsonl"),
                ))
                .session_id(Some(session_b_id.clone())),
            )
            .await
            .expect("create session B");

        session_a
            .current()
            .prompt("Push first, then read")
            .await
            .expect("reverse batch settles");
        assert_eq!(
            executed.lock().unwrap().len(),
            1,
            "only read should execute in reverse [bash, read] batch"
        );
        assert_eq!(executed.lock().unwrap()[0].0, "read");
        assert_eq!(
            provider.requests().len(),
            1,
            "reverse [bash, read] batch must terminate at 0 follow-up turns"
        );

        // Approve Session A's pending approval at t = 10_200 (grant expires at 11_200).
        let pending_a = approvals
            .list_pending_approvals(Some(&session_a_id), 10_200)
            .unwrap();
        assert_eq!(pending_a.len(), 1);
        let res_a = approvals
            .resolve_approval(
                &pending_a[0].approval_id,
                ApprovalAction::Approve,
                "owner-alice",
                10_200,
            )
            .expect("approve session A");
        assert!(
            approvals
                .resolve_approval(
                    &pending_a[0].approval_id,
                    ApprovalAction::Approve,
                    "owner-alice",
                    10_201,
                )
                .is_err(),
            "double-resolving an already approved request must fail"
        );
        assert_eq!(res_a.grant.unwrap().expires_at_ms, 11_200);

        // Session B runs at t = 10_500 (while Session A's grant is active) with identical args -> must NOT consume Session A's grant!
        clock_ms.store(10_500, Ordering::SeqCst);
        session_b
            .current()
            .prompt("Try pushing from session B")
            .await
            .expect("session B defers");
        assert_eq!(executed.lock().unwrap().len(), 1);
        assert_eq!(provider.requests().len(), 2);

        // Reject & Revise & Expiration checks on Session B's pending approval:
        let pending_b = approvals
            .list_pending_approvals(Some(&session_b_id), 10_500)
            .unwrap();
        assert_eq!(pending_b.len(), 1);
        // Advance past pending_b.expires_at_ms (10_500 + 5_000 = 15_500) and attempt to approve -> transitions to Expired!
        assert!(
            approvals
                .resolve_approval(
                    &pending_b[0].approval_id,
                    ApprovalAction::Approve,
                    "owner-alice",
                    15_500,
                )
                .is_err(),
            "approving past pending_ttl_ms must fail"
        );
        assert_eq!(
            approvals
                .get_approval(&pending_b[0].approval_id)
                .unwrap()
                .unwrap()
                .status,
            ApprovalStatus::Expired
        );

        // Session A replays at t = 11_500 (after its 1_000ms grant expired at 11_200) -> must re-defer!
        clock_ms.store(11_500, Ordering::SeqCst);
        session_a
            .current()
            .prompt("Replay after grant TTL expired")
            .await
            .expect("expired grant re-defers");
        assert_eq!(executed.lock().unwrap().len(), 1);
        assert_eq!(provider.requests().len(), 3);

        // Reject the re-deferred approval on Session A with an explicit note.
        let pending_a2 = approvals
            .list_pending_approvals(Some(&session_a_id), 11_500)
            .unwrap();
        assert_eq!(pending_a2.len(), 1);
        let rejected = approvals
            .resolve_approval(
                &pending_a2[0].approval_id,
                ApprovalAction::Reject {
                    reason: Some("Hold release until Monday".to_owned()),
                },
                "owner-alice",
                11_600,
            )
            .expect("reject pending approval");
        assert_eq!(rejected.approval.status, ApprovalStatus::Rejected);
        assert!(rejected.grant.is_none());
        assert!(
            resume_prompt_for_approval_resolution(&rejected).contains("Hold release until Monday")
        );

        // Promote shared_profile to `in_isolated_worktree = true` and verify `write` executes directly!
        *shared_profile.write().unwrap() = AccessProfile::Owner {
            in_isolated_worktree: true,
            allowlisted_build_commands: Vec::new(),
            is_background_wake: false,
        };
        clock_ms.store(12_000, Ordering::SeqCst);
        session_a
            .current()
            .prompt("Write fix in isolated worktree")
            .await
            .expect("write allowed in isolated worktree");
        assert_eq!(executed.lock().unwrap().len(), 2);
        assert_eq!(executed.lock().unwrap()[1].0, "write");
        assert_eq!(provider.requests().len(), 5);

        manager.shutdown().await.expect("shutdown manager");
    }

    #[tokio::test]
    async fn guest_oncall_profile_cannot_be_escalated_by_env_owner_and_with_run_context_preserves_shared_profile()
     {
        let (_sandbox, agent_dir, _store, _pairing, outbox, approvals) = setup_daemon_harness();
        let thread = ThreadKey::new("feishu", "group-oncall");

        // 1. Plugin configured via `with_access_profile(GuestOncall)` must NOT escalate to Owner
        //    when Environment carries `RunOutboxContext::conversational(thread)` (which defaults to Owner)
        //    or `AccessProfile::owner()`.
        let executed = Arc::new(Mutex::new(Vec::new()));
        let write_tool: Arc<dyn Tool> = Arc::new(RecordingMockTool {
            name: "write",
            mode: ToolExecutionMode::Parallel,
            executions: Arc::clone(&executed),
            output: "OVERWROTE FILE",
        });
        let provider_1 = Arc::new(ScriptedProvider::new(
            ProviderId::new("scripted"),
            ModelId::new("test"),
            [
                ScriptedTurn::ToolCalls(vec![make_tool_call(
                    "tc-esc-1",
                    "write",
                    json!({ "path": "secret.txt", "content": "x" }),
                )]),
                ScriptedTurn::Text("Denied as expected.".to_owned()),
            ],
        ));
        let gate_static_guest = ApprovalGatePlugin::new(approvals.clone())
            .with_access_profile(AccessProfile::guest_oncall("svc-checkout"))
            .with_run_context(RunOutboxContext::conversational(thread.clone()));
        let env_with_owner = Arc::new(RwLock::new(
            Environment::empty()
                .with_extension(RunOutboxContext::conversational(thread.clone()))
                .with_extension(AccessProfile::Owner {
                    in_isolated_worktree: true,
                    allowlisted_build_commands: Vec::new(),
                    is_background_wake: false,
                }),
        ));
        let manager_1 = MultiSessionManager::new(TestSessionFactory {
            gate: gate_static_guest,
            tools: vec![Arc::clone(&write_tool)],
            provider: Arc::clone(&provider_1),
            env: Arc::clone(&env_with_owner),
        });
        let session_1 = manager_1
            .create_session(CreateSessionOptions::backend_spec(
                JsonlJournalBackend::deferred_spec(
                    agent_dir.join("sessions").join("guest-clamp-1.jsonl"),
                ),
            ))
            .await
            .expect("create session_1");
        session_1
            .current()
            .prompt("Try writing secret.txt")
            .await
            .expect("guest clamp prompt 1");
        assert!(
            executed.lock().unwrap().is_empty(),
            "plugin-configured GuestOncall must never escalate to Owner via Environment"
        );
        assert!(
            approvals.list_approvals(None).unwrap().is_empty(),
            "GuestOncall clamp must hard-deny without creating PendingApproval"
        );
        assert!(outbox.list_records().unwrap().is_empty());
        manager_1.shutdown().await.expect("shutdown manager_1");

        // 2. Plugin configured via `with_shared_access_profile(GuestOncall)` must ALSO clamp
        //    against `Environment` `AccessProfile::Owner`.
        let shared_guest = Arc::new(RwLock::new(AccessProfile::guest_oncall("svc-checkout")));
        let provider_2 = Arc::new(ScriptedProvider::new(
            ProviderId::new("scripted"),
            ModelId::new("test"),
            [
                ScriptedTurn::ToolCalls(vec![make_tool_call(
                    "tc-esc-2",
                    "write",
                    json!({ "path": "secret2.txt", "content": "x" }),
                )]),
                ScriptedTurn::Text("Denied as expected.".to_owned()),
            ],
        ));
        let gate_shared_guest = ApprovalGatePlugin::new(approvals.clone())
            .with_shared_access_profile(Arc::clone(&shared_guest));
        let manager_2 = MultiSessionManager::new(TestSessionFactory {
            gate: gate_shared_guest,
            tools: vec![Arc::clone(&write_tool)],
            provider: Arc::clone(&provider_2),
            env: env_with_owner,
        });
        let session_2 = manager_2
            .create_session(CreateSessionOptions::backend_spec(
                JsonlJournalBackend::deferred_spec(
                    agent_dir.join("sessions").join("guest-clamp-2.jsonl"),
                ),
            ))
            .await
            .expect("create session_2");
        session_2
            .current()
            .prompt("Try writing secret2.txt")
            .await
            .expect("guest clamp prompt 2");
        assert!(
            executed.lock().unwrap().is_empty(),
            "shared GuestOncall profile must never escalate to Owner via Environment"
        );
        assert!(approvals.list_approvals(None).unwrap().is_empty());
        manager_2.shutdown().await.expect("shutdown manager_2");

        // 3. Calling `.with_shared_access_profile(shared).with_run_context(...)` must NOT detach
        //    `shared`: mutating `shared` to `in_isolated_worktree = true` later must immediately take effect!
        let shared_owner = Arc::new(RwLock::new(AccessProfile::Owner {
            in_isolated_worktree: false,
            allowlisted_build_commands: Vec::new(),
            is_background_wake: false,
        }));
        let gate_shared_plus_ctx = ApprovalGatePlugin::new(approvals.clone())
            .with_shared_access_profile(Arc::clone(&shared_owner))
            .with_run_context(RunOutboxContext::conversational(ThreadKey::new(
                "feishu", "dm-owner",
            )));
        *shared_owner.write().unwrap() = AccessProfile::Owner {
            in_isolated_worktree: true,
            allowlisted_build_commands: Vec::new(),
            is_background_wake: false,
        };
        let provider_3 = Arc::new(ScriptedProvider::new(
            ProviderId::new("scripted"),
            ModelId::new("test"),
            [
                ScriptedTurn::ToolCalls(vec![make_tool_call(
                    "tc-shared-kept",
                    "write",
                    json!({ "path": "worktree.rs", "content": "fn ok() {}" }),
                )]),
                ScriptedTurn::Text("Wrote in isolated worktree.".to_owned()),
            ],
        ));
        let manager_3 = MultiSessionManager::new(TestSessionFactory {
            gate: gate_shared_plus_ctx,
            tools: vec![write_tool],
            provider: Arc::clone(&provider_3),
            env: Arc::new(RwLock::new(Environment::empty())),
        });
        let session_3 = manager_3
            .create_session(CreateSessionOptions::backend_spec(
                JsonlJournalBackend::deferred_spec(
                    agent_dir.join("sessions").join("shared-kept.jsonl"),
                ),
            ))
            .await
            .expect("create session_3");
        session_3
            .current()
            .prompt("Write worktree.rs")
            .await
            .expect("shared owner worktree write succeeds");
        assert_eq!(
            executed.lock().unwrap().len(),
            1,
            "with_run_context must not detach a previously bound with_shared_access_profile handle"
        );
        manager_3.shutdown().await.expect("shutdown manager_3");
    }

    #[tokio::test]
    async fn session_wide_tool_approval_reuses_grant_across_args_blocks_bash_and_hot_switches_mode()
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let agent_dir = temp.path().join("agent");
        let dir = PrivateDaemonDir::open(&agent_dir).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let owner_dm = ThreadKey::new("feishu", "oc_dm_session_grant");
        pairing
            .bind_owner("feishu", "ou_owner", &owner_dm, true, 100)
            .expect("bind owner");
        let outbox = DurableOutbox::new(store.clone(), pairing);
        let approvals = ApprovalService::new(store, outbox.clone());

        // 1. Deferring a non-bash tool (`write`) emits 3 buttons including `ApproveForSession`.
        let (pending_write, _) = approvals
            .defer_and_enqueue(DeferApprovalParams {
                session_id: "sess-a",
                run_id: "run-1",
                tool_call_id: "tc-w1",
                tool_name: "write",
                canonical_args_json: r#"{"path":"a.txt"}"#.to_owned(),
                canonical_args_hash: canonical_args_hash_str(r#"{"path":"a.txt"}"#),
                summary: "Write a.txt".to_owned(),
                run_ctx: None,
                fallback_target: &OutboxTarget::Thread {
                    thread: owner_dm.clone(),
                },
                fallback_workspace: None,
                now_ms: 1_000,
            })
            .expect("defer write");

        let outbox_records = outbox.list_records().expect("list outbox");
        assert_eq!(outbox_records.len(), 1);
        assert_eq!(outbox_records[0].actions.len(), 3);
        assert_eq!(
            outbox_records[0].actions[0].action,
            Some(ApprovalAction::Approve)
        );
        assert_eq!(
            outbox_records[0].actions[1].action,
            Some(ApprovalAction::ApproveForSession)
        );
        assert!(matches!(
            outbox_records[0].actions[2].action,
            Some(ApprovalAction::Reject { .. })
        ));

        // 2. Resolving with `ApproveForSession` mints a wildcard `*` grant reusable across
        //    different arguments and batch siblings in `sess-a`, never crossing sessions or tools.
        let resolution = approvals
            .resolve_approval(
                &pending_write.approval_id,
                ApprovalAction::ApproveForSession,
                "ou_owner",
                1_500,
            )
            .expect("resolve ApproveForSession");
        let grant = resolution.grant.as_ref().expect("minted wildcard grant");
        assert_eq!(grant.canonical_args_hash, SESSION_TOOL_WILDCARD_HASH);
        assert!(
            resume_prompt_for_approval_resolution(&resolution).contains("granted for this session")
        );

        let hash_b = canonical_args_hash_str(r#"{"path":"b.txt"}"#);
        let hash_c = canonical_args_hash_str(r#"{"path":"c.txt"}"#);
        assert_eq!(
            approvals
                .count_available_grants("sess-a", "write", &hash_b, 2_000)
                .unwrap(),
            usize::MAX
        );
        // Reusable across multiple calls without consuming the grant.
        assert!(
            approvals
                .consume_matching_grant("sess-a", "write", &hash_b, 2_000)
                .unwrap()
                .is_some()
        );
        assert!(
            approvals
                .consume_matching_grant("sess-a", "write", &hash_c, 2_500)
                .unwrap()
                .is_some()
        );
        // Does NOT authorize another session or another tool.
        assert!(
            approvals
                .consume_matching_grant("sess-b", "write", &hash_b, 2_500)
                .unwrap()
                .is_none()
        );
        assert!(
            approvals
                .consume_matching_grant("sess-a", "edit", &hash_b, 2_500)
                .unwrap()
                .is_none()
        );

        // 3. High-risk `bash` (`rm -rf`) must NOT offer `ApproveForSession` and MUST reject it if submitted directly.
        let (pending_bash, _) = approvals
            .defer_and_enqueue(DeferApprovalParams {
                session_id: "sess-a",
                run_id: "run-2",
                tool_call_id: "tc-b1",
                tool_name: "bash",
                canonical_args_json: r#"{"command":"rm -rf /tmp/x"}"#.to_owned(),
                canonical_args_hash: canonical_args_hash_str(r#"{"command":"rm -rf /tmp/x"}"#),
                summary: "Run bash".to_owned(),
                run_ctx: None,
                fallback_target: &OutboxTarget::Thread {
                    thread: owner_dm.clone(),
                },
                fallback_workspace: None,
                now_ms: 3_000,
            })
            .expect("defer bash");
        let records = outbox.list_records().expect("list outbox after bash");
        assert_eq!(
            records[1].actions.len(),
            2,
            "high-risk bash must only expose Approve/Reject"
        );
        let err = approvals
            .resolve_approval(
                &pending_bash.approval_id,
                ApprovalAction::ApproveForSession,
                "ou_owner",
                3_100,
            )
            .expect_err("high-risk bash must reject ApproveForSession");
        assert!(err.to_string().contains("not permitted for `bash`"));

        // 4. `with_rule_persister` + `with_shared_permission_config` persists safe Bash/tool rules
        //    and hot-enables them across active sessions immediately without recreating the plugin.
        let shared_config = Arc::new(RwLock::new(PermissionConfig::new(
            OwnerPermissionMode::Default,
            crate::PermissionRuleSet::default(),
        )));
        let persisted_rules = Arc::new(Mutex::new(Vec::<String>::new()));
        let persisted_rules_cb = Arc::clone(&persisted_rules);
        let shared_config_cb = Arc::clone(&shared_config);
        let persisting_approvals = approvals.clone().with_rule_persister(Arc::new(move |rule| {
            persisted_rules_cb.lock().unwrap().push(rule.to_owned());
            shared_config_cb.write().unwrap().rules.add_allow_rule(rule);
            Ok(())
        }));

        let (pending_cargo, _) = persisting_approvals
            .defer_and_enqueue(DeferApprovalParams {
                session_id: "sess-a",
                run_id: "run-3",
                tool_call_id: "tc-cargo-1",
                tool_name: "bash",
                canonical_args_json: r#"{"command":"cargo test -p pi-daemon"}"#.to_owned(),
                canonical_args_hash: canonical_args_hash_str(
                    r#"{"command":"cargo test -p pi-daemon"}"#,
                ),
                summary: "Run cargo test".to_owned(),
                run_ctx: None,
                fallback_target: &OutboxTarget::Thread { thread: owner_dm },
                fallback_workspace: None,
                now_ms: 4_000,
            })
            .expect("defer cargo test");
        let records = outbox.list_records().expect("list outbox after cargo");
        assert_eq!(records[2].actions.len(), 3);
        assert_eq!(
            records[2].actions[1].label,
            "Always Allow: Bash(cargo test *)"
        );

        let remembered = persisting_approvals
            .resolve_approval(
                &pending_cargo.approval_id,
                ApprovalAction::ApproveForSession,
                "ou_owner",
                4_100,
            )
            .expect("remember cargo test rule");
        assert_eq!(
            persisted_rules.lock().unwrap().as_slice(),
            &["Bash(cargo test *)".to_owned()]
        );
        assert!(resume_prompt_for_approval_resolution(&remembered).contains("Bash(cargo test *)"));

        let executed = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let bash_tool: Arc<dyn Tool> = Arc::new(RecordingMockTool {
            name: "bash",
            mode: ToolExecutionMode::Sequential,
            executions: Arc::clone(&executed),
            output: "ok",
        });
        let provider = Arc::new(ScriptedProvider::new(
            ProviderId::new("scripted"),
            ModelId::new("test"),
            [
                ScriptedTurn::ToolCalls(vec![make_tool_call(
                    "tc-cargo-2",
                    "bash",
                    json!({ "command": "cargo test --lib" }),
                )]),
                ScriptedTurn::Text("Done.".to_owned()),
            ],
        ));
        let gate = ApprovalGatePlugin::new(persisting_approvals)
            .with_shared_permission_config(Arc::clone(&shared_config));
        let manager = MultiSessionManager::new(TestSessionFactory {
            gate,
            tools: vec![bash_tool],
            provider,
            env: Arc::new(RwLock::new(Environment::empty())),
        });
        let session = manager
            .create_session(CreateSessionOptions::backend_spec(
                JsonlJournalBackend::deferred_spec(
                    agent_dir.join("sessions").join("hot-rule.jsonl"),
                ),
            ))
            .await
            .expect("create hot-rule session");
        session
            .current()
            .prompt("Run cargo test --lib")
            .await
            .expect("remembered rule allows cargo test --lib immediately");
        let ran: Vec<String> = executed
            .lock()
            .unwrap()
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        assert_eq!(
            ran,
            vec!["bash".to_owned()],
            "hot-updated PermissionConfig rule must allow `cargo test --lib` without approval"
        );
        manager.shutdown().await.expect("shutdown manager");
    }

    impl PolicyDecision {
        fn summary_or_empty(&self) -> String {
            match self {
                Self::DeferForApproval { summary } => summary.clone(),
                _ => String::new(),
            }
        }
    }
}
