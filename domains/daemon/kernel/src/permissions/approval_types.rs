use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_plugin::AbortSignal;
use pi_plugin::channel::ThreadKey;
use serde::{Deserialize, Serialize};

use crate::DaemonError;

/// Callback invoked when the owner chooses to remember an approval as a persistent
/// `permissions.allow` rule (for example, appending to global `settings.json` and updating
/// the live shared [`crate::PermissionConfig`]).
pub type RulePersister = Arc<dyn Fn(&str) -> Result<(), DaemonError> + Send + Sync>;

/// Canonical plugin identifier for [`crate::ApprovalGatePlugin`].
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

/// Outcome returned by [`crate::ApprovalService::resolve_approval`].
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

pub(super) struct RegisteredInlineApprover {
    pub(super) token: u64,
    pub(super) approver: Arc<dyn InlineApprover>,
}

#[derive(Default)]
pub(super) struct InlineApproverRegistry {
    pub(super) next_token: std::sync::atomic::AtomicU64,
    pub(super) by_session: Mutex<HashMap<String, RegisteredInlineApprover>>,
}

/// RAII registration guard that detaches an [`InlineApprover`] when dropped.
pub struct InlineApproverGuard {
    pub(super) registry: Arc<InlineApproverRegistry>,
    pub(super) session_id: String,
    pub(super) token: u64,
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

/// Builds a concise user follow-up message for resuming a session after [`crate::ApprovalService::resolve_approval`].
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
