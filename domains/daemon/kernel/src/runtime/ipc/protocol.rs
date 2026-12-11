use std::net::SocketAddr;
use std::path::PathBuf;

use pi_core::Message;
use pi_plugin::channel::{ChannelDiagnostic, ThreadKey};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use crate::{ApprovalResolution, DaemonError, DreamOutcomeStatus, DreamingState, PendingApproval};

/// Maximum single NDJSON IPC frame size accepted over `daemon.sock` (16 MiB).
pub const MAX_IPC_FRAME_BYTES: usize = 16 * 1024 * 1024;

fn default_true() -> bool {
    true
}

/// Counts of [`crate::DurableInbox`] events grouped by lifecycle status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxQueueCounts {
    pub pending: usize,
    pub claimed: usize,
    pub completed: usize,
}

/// Counts of [`crate::DurableOutbox`] items grouped by [`crate::OutboxStatus`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxStatusCounts {
    pub pending: usize,
    pub held_for_quiet_hours: usize,
    pub delivered: usize,
    pub merged: usize,
    pub local_retained: usize,
    pub dead_letter: usize,
}

/// Persisted owner binding entry reported by [`DaemonPairReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerPairingEntry {
    pub channel_id: String,
    pub owner_user_id: String,
    pub paired_thread: ThreadKey,
    pub paired_at_ms: i64,
}

/// Point-in-time health and queue summary returned by [`IpcRequest::Status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonStatusReport {
    pub pid: u32,
    pub started_at_ms: i64,
    pub uptime_ms: u64,
    pub socket_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_listen_addr: Option<SocketAddr>,
    pub channel_generation: u64,
    pub active_channels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub channel_diagnostics: Vec<ChannelDiagnostic>,
    pub inbox: InboxQueueCounts,
    pub pending_approvals: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_approval_ids: Vec<String>,
    pub active_in_memory_sessions: usize,
    pub outbox: OutboxStatusCounts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_owner_route: Option<ThreadKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<crate::OwnerPermissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_rules: Option<crate::PermissionRuleCounts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dreaming: Option<DreamingState>,
}

/// Generation swap summary returned by [`IpcRequest::Reload`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonReloadReport {
    pub channel_generation: u64,
    pub active_channels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

/// Pairing code / registry report returned by [`IpcRequest::Pair`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonPairReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_owner_route: Option<ThreadKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owner_pairings: Vec<OwnerPairingEntry>,
}

/// Domain-neutral managed Git worktree descriptor returned over `daemon.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonWorktreeInfo {
    pub workspace_name: String,
    pub session_id: String,
    pub short_session_id: String,
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub base_ref: String,
    pub base_commit: String,
    pub created_at_ms: i64,
    pub last_accessed_at_ms: i64,
}

/// Known daemon session entry returned by [`IpcRequest::ListSessions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSessionSummary {
    pub session_id: String,
    pub thread: ThreadKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub session_jsonl_path: PathBuf,
    pub is_running: bool,
    pub in_memory: bool,
    pub pending_approvals: usize,
    pub updated_at_ms: i64,
}

/// Initial state frame streamed upon [`IpcRequest::SubscribeSession`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSessionSnapshot {
    pub session_id: String,
    pub thread: ThreadKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub session_jsonl_path: PathBuf,
    pub is_running: bool,
    pub in_memory: bool,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default)]
    pub pending_approvals: Vec<PendingApproval>,
}

/// Live NDJSON event frame streamed after [`DaemonSessionSnapshot`] on [`IpcRequest::SubscribeSession`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "event",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum DaemonLiveEvent {
    TextDelta {
        session_id: String,
        delta: String,
    },
    ThinkingDelta {
        session_id: String,
        delta: String,
    },
    MessageAdded {
        session_id: String,
        message: Box<Message>,
    },
    ToolStart {
        session_id: String,
        tool_call_id: String,
        tool_name: String,
        args_json: String,
    },
    ToolEnd {
        session_id: String,
        tool_call_id: String,
        tool_name: String,
        output_preview: String,
        is_error: bool,
    },
    ApprovalRequested {
        session_id: String,
        approval: Box<PendingApproval>,
    },
    ApprovalResolved {
        session_id: String,
        approval: Box<PendingApproval>,
    },
    RunStarted {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claim_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<ThreadKey>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to_message_id: Option<String>,
    },
    RunFinished {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claim_id: Option<String>,
        deferred_for_approval: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

impl<'de> Deserialize<'de> for DaemonLiveEvent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Head {
            event: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct MessageAddedPayload {
            session_id: String,
            message: Box<Message>,
        }
        #[derive(Deserialize)]
        #[serde(
            tag = "event",
            rename_all = "camelCase",
            rename_all_fields = "camelCase"
        )]
        enum NonMessageEvent {
            TextDelta {
                session_id: String,
                delta: String,
            },
            ThinkingDelta {
                session_id: String,
                delta: String,
            },
            ToolStart {
                session_id: String,
                tool_call_id: String,
                tool_name: String,
                args_json: String,
            },
            ToolEnd {
                session_id: String,
                tool_call_id: String,
                tool_name: String,
                output_preview: String,
                is_error: bool,
            },
            ApprovalRequested {
                session_id: String,
                approval: Box<PendingApproval>,
            },
            ApprovalResolved {
                session_id: String,
                approval: Box<PendingApproval>,
            },
            RunStarted {
                session_id: String,
                #[serde(default)]
                claim_id: Option<String>,
                #[serde(default)]
                thread: Option<ThreadKey>,
                #[serde(default)]
                reply_to_message_id: Option<String>,
            },
            RunFinished {
                session_id: String,
                #[serde(default)]
                claim_id: Option<String>,
                deferred_for_approval: bool,
                #[serde(default)]
                error: Option<String>,
            },
        }

        let raw = Box::<serde_json::value::RawValue>::deserialize(deserializer)?;
        let Head { event } = serde_json::from_str(raw.get()).map_err(serde::de::Error::custom)?;
        if event == "messageAdded" {
            let payload: MessageAddedPayload =
                serde_json::from_str(raw.get()).map_err(serde::de::Error::custom)?;
            return Ok(Self::MessageAdded {
                session_id: payload.session_id,
                message: payload.message,
            });
        }
        let other: NonMessageEvent =
            serde_json::from_str(raw.get()).map_err(serde::de::Error::custom)?;
        Ok(match other {
            NonMessageEvent::TextDelta { session_id, delta } => {
                Self::TextDelta { session_id, delta }
            }
            NonMessageEvent::ThinkingDelta { session_id, delta } => {
                Self::ThinkingDelta { session_id, delta }
            }
            NonMessageEvent::ToolStart {
                session_id,
                tool_call_id,
                tool_name,
                args_json,
            } => Self::ToolStart {
                session_id,
                tool_call_id,
                tool_name,
                args_json,
            },
            NonMessageEvent::ToolEnd {
                session_id,
                tool_call_id,
                tool_name,
                output_preview,
                is_error,
            } => Self::ToolEnd {
                session_id,
                tool_call_id,
                tool_name,
                output_preview,
                is_error,
            },
            NonMessageEvent::ApprovalRequested {
                session_id,
                approval,
            } => Self::ApprovalRequested {
                session_id,
                approval,
            },
            NonMessageEvent::ApprovalResolved {
                session_id,
                approval,
            } => Self::ApprovalResolved {
                session_id,
                approval,
            },
            NonMessageEvent::RunStarted {
                session_id,
                claim_id,
                thread,
                reply_to_message_id,
            } => Self::RunStarted {
                session_id,
                claim_id,
                thread,
                reply_to_message_id,
            },
            NonMessageEvent::RunFinished {
                session_id,
                claim_id,
                deferred_for_approval,
                error,
            } => Self::RunFinished {
                session_id,
                claim_id,
                deferred_for_approval,
                error,
            },
        })
    }
}

impl DaemonLiveEvent {
    pub fn session_id(&self) -> &str {
        match self {
            Self::TextDelta { session_id, .. }
            | Self::ThinkingDelta { session_id, .. }
            | Self::MessageAdded { session_id, .. }
            | Self::ToolStart { session_id, .. }
            | Self::ToolEnd { session_id, .. }
            | Self::ApprovalRequested { session_id, .. }
            | Self::ApprovalResolved { session_id, .. }
            | Self::RunStarted { session_id, .. }
            | Self::RunFinished { session_id, .. } => session_id,
        }
    }
}

/// Takeover lease handoff payload returned by [`IpcRequest::ReleaseSessionLease`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLeaseRelease {
    pub session_id: String,
    pub thread: ThreadKey,
    pub session_jsonl_path: PathBuf,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// Session adoption confirmation returned by [`IpcRequest::Handoff`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonHandoffReport {
    pub session_id: String,
    pub thread: ThreadKey,
    pub session_jsonl_path: PathBuf,
}

/// Steering/prompt confirmation returned by [`IpcRequest::SteerSession`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSteerReport {
    pub session_id: String,
    pub thread: ThreadKey,
    pub steered_live_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_inbox_receipt_id: Option<String>,
}

/// Execution summary returned by [`IpcRequest::TriggerDream`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonDreamReport {
    pub status: DreamOutcomeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub reviewed_sessions: usize,
    pub pruned_checkpoints: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub state: DreamingState,
}

/// NDJSON request sent by local CLI/TUI clients over `<agent_dir>/daemon/daemon.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum IpcRequest {
    Status,
    Reload,
    Stop,
    Pair {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel_id: Option<String>,
        #[serde(default)]
        list: bool,
    },
    Approve {
        approval_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor_id: Option<String>,
        #[serde(default)]
        session_wide: bool,
    },
    Reject {
        approval_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor_id: Option<String>,
        #[serde(default = "default_true")]
        wake: bool,
    },
    Revise {
        approval_id: String,
        instruction: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor_id: Option<String>,
    },
    Handoff {
        session_id_or_path: String,
        thread: ThreadKey,
    },
    WorktreeList,
    WorktreePrune {
        max_idle_ms: i64,
    },
    ListSessions,
    SubscribeSession {
        target: String,
    },
    SteerSession {
        target: String,
        text: String,
    },
    InterruptSession {
        target: String,
    },
    ReleaseSessionLease {
        target: String,
    },
    TriggerDream {
        #[serde(default)]
        force: bool,
    },
}

/// NDJSON response or stream frame emitted over `<agent_dir>/daemon/daemon.sock`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum IpcResponse {
    Error {
        code: String,
        message: String,
    },
    Status {
        status: Box<DaemonStatusReport>,
    },
    Reloaded {
        report: DaemonReloadReport,
    },
    Stopping,
    Paired {
        report: Box<DaemonPairReport>,
    },
    ApprovalResolved {
        resolution: Box<ApprovalResolution>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wake_receipt_id: Option<String>,
    },
    HandedOff {
        report: DaemonHandoffReport,
    },
    Worktrees {
        worktrees: Vec<DaemonWorktreeInfo>,
    },
    WorktreesPruned {
        pruned: Vec<DaemonWorktreeInfo>,
    },
    Sessions {
        sessions: Vec<DaemonSessionSummary>,
    },
    Snapshot {
        snapshot: Box<DaemonSessionSnapshot>,
    },
    LiveEvent {
        event: Box<DaemonLiveEvent>,
    },
    SessionSteered {
        report: DaemonSteerReport,
    },
    SessionInterrupted {
        session_id: String,
        was_running: bool,
    },
    LeaseReleased {
        release: SessionLeaseRelease,
    },
    DreamReport(DaemonDreamReport),
}

impl<'de> Deserialize<'de> for IpcResponse {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Head {
            #[serde(rename = "type")]
            kind: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct SnapshotPayload {
            snapshot: Box<DaemonSessionSnapshot>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct LiveEventPayload {
            event: Box<DaemonLiveEvent>,
        }
        #[derive(Deserialize)]
        #[serde(
            tag = "type",
            rename_all = "camelCase",
            rename_all_fields = "camelCase"
        )]
        enum NonStreamResponse {
            Error {
                code: String,
                message: String,
            },
            Status {
                status: Box<DaemonStatusReport>,
            },
            Reloaded {
                report: DaemonReloadReport,
            },
            Stopping,
            Paired {
                report: Box<DaemonPairReport>,
            },
            ApprovalResolved {
                resolution: Box<ApprovalResolution>,
                #[serde(default)]
                wake_receipt_id: Option<String>,
            },
            HandedOff {
                report: DaemonHandoffReport,
            },
            Worktrees {
                worktrees: Vec<DaemonWorktreeInfo>,
            },
            WorktreesPruned {
                pruned: Vec<DaemonWorktreeInfo>,
            },
            Sessions {
                sessions: Vec<DaemonSessionSummary>,
            },
            SessionSteered {
                report: DaemonSteerReport,
            },
            SessionInterrupted {
                session_id: String,
                was_running: bool,
            },
            LeaseReleased {
                release: SessionLeaseRelease,
            },
            DreamReport(DaemonDreamReport),
        }

        let raw = Box::<serde_json::value::RawValue>::deserialize(deserializer)?;
        let Head { kind } = serde_json::from_str(raw.get()).map_err(serde::de::Error::custom)?;
        match kind.as_str() {
            "snapshot" => {
                let payload: SnapshotPayload =
                    serde_json::from_str(raw.get()).map_err(serde::de::Error::custom)?;
                Ok(Self::Snapshot {
                    snapshot: payload.snapshot,
                })
            }
            "liveEvent" => {
                let payload: LiveEventPayload =
                    serde_json::from_str(raw.get()).map_err(serde::de::Error::custom)?;
                Ok(Self::LiveEvent {
                    event: payload.event,
                })
            }
            _ => {
                let other: NonStreamResponse =
                    serde_json::from_str(raw.get()).map_err(serde::de::Error::custom)?;
                Ok(match other {
                    NonStreamResponse::Error { code, message } => Self::Error { code, message },
                    NonStreamResponse::Status { status } => Self::Status { status },
                    NonStreamResponse::Reloaded { report } => Self::Reloaded { report },
                    NonStreamResponse::Stopping => Self::Stopping,
                    NonStreamResponse::Paired { report } => Self::Paired { report },
                    NonStreamResponse::ApprovalResolved {
                        resolution,
                        wake_receipt_id,
                    } => Self::ApprovalResolved {
                        resolution,
                        wake_receipt_id,
                    },
                    NonStreamResponse::HandedOff { report } => Self::HandedOff { report },
                    NonStreamResponse::Worktrees { worktrees } => Self::Worktrees { worktrees },
                    NonStreamResponse::WorktreesPruned { pruned } => {
                        Self::WorktreesPruned { pruned }
                    }
                    NonStreamResponse::Sessions { sessions } => Self::Sessions { sessions },
                    NonStreamResponse::SessionSteered { report } => Self::SessionSteered { report },
                    NonStreamResponse::SessionInterrupted {
                        session_id,
                        was_running,
                    } => Self::SessionInterrupted {
                        session_id,
                        was_running,
                    },
                    NonStreamResponse::LeaseReleased { release } => Self::LeaseReleased { release },
                    NonStreamResponse::DreamReport(report) => Self::DreamReport(report),
                })
            }
        }
    }
}

pub(crate) async fn write_ndjson_frame<W, T>(writer: &mut W, frame: &T) -> Result<(), DaemonError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let mut bytes = serde_json::to_vec(frame)
        .map_err(|err| DaemonError::InvalidInput(format!("failed encoding IPC JSON: {err}")))?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

pub(crate) async fn read_ndjson_frame<R, T>(reader: &mut R) -> Result<Option<T>, DaemonError>
where
    R: AsyncBufRead + Unpin,
    T: DeserializeOwned,
{
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(newline_pos) = available.iter().position(|&b| b == b'\n') {
            let take_len = newline_pos + 1;
            if buf.len().saturating_add(take_len) > MAX_IPC_FRAME_BYTES {
                return Err(DaemonError::InvalidInput(format!(
                    "IPC frame exceeds maximum size ({MAX_IPC_FRAME_BYTES} bytes)"
                )));
            }
            buf.extend_from_slice(&available[..newline_pos]);
            reader.consume(take_len);
            break;
        }
        let chunk_len = available.len();
        if buf.len().saturating_add(chunk_len) > MAX_IPC_FRAME_BYTES {
            return Err(DaemonError::InvalidInput(format!(
                "IPC frame exceeds maximum size ({MAX_IPC_FRAME_BYTES} bytes)"
            )));
        }
        buf.extend_from_slice(available);
        reader.consume(chunk_len);
    }

    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    let decoded = serde_json::from_slice::<T>(&buf)
        .map_err(|err| DaemonError::InvalidInput(format!("malformed IPC JSON frame: {err}")))?;
    Ok(Some(decoded))
}

pub(super) fn map_ipc_error(code: &str, message: String) -> DaemonError {
    match code {
        "fatal_storage" => DaemonError::FatalStorage(message),
        "transient_storage" => DaemonError::TransientStorage(message),
        "insecure_path" => DaemonError::InsecurePath(message),
        _ => DaemonError::InvalidInput(message),
    }
}
