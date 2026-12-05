//! Generic asynchronous background activity snapshots and read-only isolated-session progress.
//!
//! Feature plugins publish semantic [`ActivitySnapshot`]s through [`crate::SessionContext`] so
//! frontends (TUI, RPC, ACP, Web) can render live status indicators and invalidate transcript cards
//! without knowing plugin-specific tool names or checkpoint schemas.

use std::fmt;
use std::sync::Arc;

use pi_core::ToolCallId;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tokio::sync::mpsc;

/// Stable identity for one plugin-managed background activity (for example a subagent ID).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ActivityId(pub String);

impl ActivityId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for ActivityId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for ActivityId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl fmt::Display for ActivityId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Lifecycle state of one background activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityStatus {
    Queued,
    Starting,
    Running,
    Interrupting,
    Completed,
    Failed,
    Interrupted,
    TimedOut,
}

impl ActivityStatus {
    pub const fn is_in_flight(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Starting | Self::Running | Self::Interrupting
        )
    }

    pub const fn is_spinning(self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Interrupting)
    }
}

/// Product-facing snapshot of one plugin-managed background activity.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivitySnapshot {
    pub id: ActivityId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<ActivityId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_tool_call_id: Option<ToolCallId>,
    /// Plugin-defined category (e.g. `"subagent"`, `"shell"`, `"mcp"`).
    pub kind: String,
    pub status: ActivityStatus,
    /// Compact label for status bars and editor borders (e.g. `"scout: bash"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_bar_label: Option<String>,
    /// Shorter fallback label when multiple activities share a narrow status bar (e.g. `"scout"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_bar_compact_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<u64>,
    /// Optional plugin-specific structured state for presenters or RPC consumers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Arc<RawValue>>,
}

impl PartialEq for ActivitySnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.parent_id == other.parent_id
            && self.linked_tool_call_id == other.linked_tool_call_id
            && self.kind == other.kind
            && self.status == other.status
            && self.status_bar_label == other.status_bar_label
            && self.status_bar_compact_label == other.status_bar_compact_label
            && self.started_at_ms == other.started_at_ms
            && self.updated_at_ms == other.updated_at_ms
            && match (&self.detail, &other.detail) {
                (Some(left), Some(right)) => crate::raw_codec::document_eq(left, right),
                (None, None) => true,
                _ => false,
            }
    }
}

impl Eq for ActivitySnapshot {}

/// Read-only view of session activities passed into presentation callbacks.
pub trait ActivityLookup: Send + Sync {
    fn get(&self, id: &ActivityId) -> Option<&ActivitySnapshot>;

    fn by_tool_call(&self, tool_call_id: &ToolCallId) -> Option<&ActivitySnapshot>;

    fn all(&self) -> Vec<&ActivitySnapshot>;
}

/// Empty activity lookup for standalone or static rendering tests.
#[derive(Debug, Default, Clone, Copy)]
pub struct EmptyActivityLookup;

impl ActivityLookup for EmptyActivityLookup {
    fn get(&self, _id: &ActivityId) -> Option<&ActivitySnapshot> {
        None
    }

    fn by_tool_call(&self, _tool_call_id: &ToolCallId) -> Option<&ActivitySnapshot> {
        None
    }

    fn all(&self) -> Vec<&ActivitySnapshot> {
        Vec::new()
    }
}

/// Status of one observed tool step inside an isolated child session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolatedToolProgressStatus {
    Running,
    Succeeded,
    Failed,
}

/// Read-only summary of one tool execution inside an isolated child session.
#[derive(Debug, Clone)]
pub struct IsolatedToolProgressStep {
    pub call_id: ToolCallId,
    pub tool_name: String,
    pub args: Option<Arc<RawValue>>,
    pub status: IsolatedToolProgressStatus,
    pub duration_ms: Option<f64>,
}

/// Initial read-only progress snapshot emitted when subscribing to an isolated session.
#[derive(Debug, Clone, Default)]
pub struct IsolatedSessionProgressSnapshot {
    pub is_running: bool,
    pub completed_steps: Vec<IsolatedToolProgressStep>,
    pub active_tool: Option<IsolatedToolProgressStep>,
    pub streaming_preview: Option<String>,
    pub total_tokens: u64,
}

/// Semantic read-only progress events streamed from a managed isolated child session.
#[derive(Debug, Clone)]
pub enum IsolatedSessionProgressEvent {
    Snapshot(IsolatedSessionProgressSnapshot),
    AgentStarted,
    ToolStarted {
        call_id: ToolCallId,
        tool_name: String,
        args: Arc<RawValue>,
    },
    ToolFinished {
        call_id: ToolCallId,
        tool_name: String,
        is_error: bool,
        duration_ms: Option<f64>,
    },
    TextDelta {
        delta: String,
    },
    TokensUpdated {
        total_tokens: u64,
    },
    Settled,
    Closed,
}

/// Dropping this subscription closes its channel and signals the host progress bridge to stop.
pub struct IsolatedSessionProgressSubscription {
    receiver: mpsc::UnboundedReceiver<IsolatedSessionProgressEvent>,
}

impl IsolatedSessionProgressSubscription {
    pub fn from_receiver(receiver: mpsc::UnboundedReceiver<IsolatedSessionProgressEvent>) -> Self {
        Self { receiver }
    }

    pub async fn recv(&mut self) -> Option<IsolatedSessionProgressEvent> {
        self.receiver.recv().await
    }

    pub fn try_recv(&mut self) -> Result<IsolatedSessionProgressEvent, mpsc::error::TryRecvError> {
        self.receiver.try_recv()
    }
}
