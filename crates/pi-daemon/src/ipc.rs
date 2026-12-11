use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use pi_core::Message;
use pi_plugin::channel::{ChannelDiagnostic, ThreadKey};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::{ApprovalResolution, DaemonError, PendingApproval};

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

/// Allowlisted shared Oncall group entry reported by [`DaemonPairReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OncallGroupEntry {
    pub channel_id: String,
    pub conversation_id: String,
    pub workspace: String,
    pub updated_at_ms: i64,
}

/// Specification for allowlisting a shared Oncall group via [`IpcRequest::Pair`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OncallGroupSpec {
    pub channel_id: String,
    pub conversation_id: String,
    pub workspace: String,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub oncall_groups: Vec<OncallGroupEntry>,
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
    pub is_guest_oncall: bool,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        oncall_group: Option<OncallGroupSpec>,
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

fn map_ipc_error(code: &str, message: String) -> DaemonError {
    match code {
        "fatal_storage" => DaemonError::FatalStorage(message),
        "transient_storage" => DaemonError::TransientStorage(message),
        "insecure_path" => DaemonError::InsecurePath(message),
        _ => DaemonError::InvalidInput(message),
    }
}

/// Live NDJSON subscription stream returned by [`DaemonIpcClient::subscribe_session`].
///
/// Dropping this handle closes the underlying Unix socket cleanly without interrupting
/// the daemon session.
pub struct DaemonSessionEventStream {
    pub(crate) reader: BufReader<UnixStream>,
}

impl std::fmt::Debug for DaemonSessionEventStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DaemonSessionEventStream")
            .finish_non_exhaustive()
    }
}

impl DaemonSessionEventStream {
    pub async fn next_event(&mut self) -> Result<Option<DaemonLiveEvent>, DaemonError> {
        match read_ndjson_frame::<_, IpcResponse>(&mut self.reader).await? {
            None => Ok(None),
            Some(IpcResponse::LiveEvent { event }) => Ok(Some(*event)),
            Some(IpcResponse::Error { code, message }) => Err(map_ipc_error(&code, message)),
            Some(other) => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC frame on SubscribeSession stream: {other:?}"
            ))),
        }
    }
}

/// Client for `<agent_dir>/daemon/daemon.sock` NDJSON control and streaming IPC.
#[derive(Debug, Clone)]
pub struct DaemonIpcClient {
    socket_path: PathBuf,
}

impl DaemonIpcClient {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
        }
    }

    pub fn for_agent_dir(agent_dir: &Path) -> Self {
        Self::new(agent_dir.join("daemon").join("daemon.sock"))
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub async fn raw_request(&self, req: &IpcRequest) -> Result<IpcResponse, DaemonError> {
        let mut stream = UnixStream::connect(&self.socket_path).await?;
        write_ndjson_frame(&mut stream, req).await?;
        let mut reader = BufReader::new(stream);
        read_ndjson_frame::<_, IpcResponse>(&mut reader)
            .await?
            .ok_or_else(|| {
                DaemonError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "daemon closed IPC socket before responding",
                ))
            })
    }

    pub async fn request(&self, req: &IpcRequest) -> Result<IpcResponse, DaemonError> {
        match self.raw_request(req).await? {
            IpcResponse::Error { code, message } => Err(map_ipc_error(&code, message)),
            ok => Ok(ok),
        }
    }

    pub async fn status(&self) -> Result<DaemonStatusReport, DaemonError> {
        match self.request(&IpcRequest::Status).await? {
            IpcResponse::Status { status } => Ok(*status),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC response for Status: {other:?}"
            ))),
        }
    }

    pub async fn reload(&self) -> Result<DaemonReloadReport, DaemonError> {
        match self.request(&IpcRequest::Reload).await? {
            IpcResponse::Reloaded { report } => Ok(report),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC response for Reload: {other:?}"
            ))),
        }
    }

    pub async fn stop(&self) -> Result<(), DaemonError> {
        match self.request(&IpcRequest::Stop).await? {
            IpcResponse::Stopping => Ok(()),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC response for Stop: {other:?}"
            ))),
        }
    }

    pub async fn pair(
        &self,
        channel_id: Option<String>,
        list: bool,
        oncall_group: Option<OncallGroupSpec>,
    ) -> Result<DaemonPairReport, DaemonError> {
        match self
            .request(&IpcRequest::Pair {
                channel_id,
                list,
                oncall_group,
            })
            .await?
        {
            IpcResponse::Paired { report } => Ok(*report),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC response for Pair: {other:?}"
            ))),
        }
    }

    pub async fn approve(
        &self,
        approval_id: impl Into<String>,
        actor_id: Option<String>,
    ) -> Result<(ApprovalResolution, Option<String>), DaemonError> {
        self.approve_with_scope(approval_id, actor_id, false).await
    }

    pub async fn approve_for_session(
        &self,
        approval_id: impl Into<String>,
        actor_id: Option<String>,
    ) -> Result<(ApprovalResolution, Option<String>), DaemonError> {
        self.approve_with_scope(approval_id, actor_id, true).await
    }

    pub async fn approve_with_scope(
        &self,
        approval_id: impl Into<String>,
        actor_id: Option<String>,
        session_wide: bool,
    ) -> Result<(ApprovalResolution, Option<String>), DaemonError> {
        match self
            .request(&IpcRequest::Approve {
                approval_id: approval_id.into(),
                actor_id,
                session_wide,
            })
            .await?
        {
            IpcResponse::ApprovalResolved {
                resolution,
                wake_receipt_id,
            } => Ok((*resolution, wake_receipt_id)),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC response for Approve: {other:?}"
            ))),
        }
    }

    pub async fn reject(
        &self,
        approval_id: impl Into<String>,
        reason: Option<String>,
        actor_id: Option<String>,
    ) -> Result<(ApprovalResolution, Option<String>), DaemonError> {
        self.reject_with_wake(approval_id, reason, actor_id, true)
            .await
    }

    pub async fn dismiss_approval(
        &self,
        approval_id: impl Into<String>,
        reason: Option<String>,
        actor_id: Option<String>,
    ) -> Result<ApprovalResolution, DaemonError> {
        let (resolution, _wake) = self
            .reject_with_wake(approval_id, reason, actor_id, false)
            .await?;
        Ok(resolution)
    }

    pub async fn reject_with_wake(
        &self,
        approval_id: impl Into<String>,
        reason: Option<String>,
        actor_id: Option<String>,
        wake: bool,
    ) -> Result<(ApprovalResolution, Option<String>), DaemonError> {
        match self
            .request(&IpcRequest::Reject {
                approval_id: approval_id.into(),
                reason,
                actor_id,
                wake,
            })
            .await?
        {
            IpcResponse::ApprovalResolved {
                resolution,
                wake_receipt_id,
            } => Ok((*resolution, wake_receipt_id)),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC response for Reject: {other:?}"
            ))),
        }
    }

    pub async fn revise(
        &self,
        approval_id: impl Into<String>,
        instruction: impl Into<String>,
        actor_id: Option<String>,
    ) -> Result<(ApprovalResolution, Option<String>), DaemonError> {
        match self
            .request(&IpcRequest::Revise {
                approval_id: approval_id.into(),
                instruction: instruction.into(),
                actor_id,
            })
            .await?
        {
            IpcResponse::ApprovalResolved {
                resolution,
                wake_receipt_id,
            } => Ok((*resolution, wake_receipt_id)),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC response for Revise: {other:?}"
            ))),
        }
    }

    pub async fn handoff(
        &self,
        session_id_or_path: impl Into<String>,
        thread: ThreadKey,
    ) -> Result<DaemonHandoffReport, DaemonError> {
        match self
            .request(&IpcRequest::Handoff {
                session_id_or_path: session_id_or_path.into(),
                thread,
            })
            .await?
        {
            IpcResponse::HandedOff { report } => Ok(report),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC response for Handoff: {other:?}"
            ))),
        }
    }

    pub async fn worktree_list(&self) -> Result<Vec<DaemonWorktreeInfo>, DaemonError> {
        match self.request(&IpcRequest::WorktreeList).await? {
            IpcResponse::Worktrees { worktrees } => Ok(worktrees),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC response for WorktreeList: {other:?}"
            ))),
        }
    }

    pub async fn worktree_prune(
        &self,
        max_idle_ms: i64,
    ) -> Result<Vec<DaemonWorktreeInfo>, DaemonError> {
        match self
            .request(&IpcRequest::WorktreePrune { max_idle_ms })
            .await?
        {
            IpcResponse::WorktreesPruned { pruned } => Ok(pruned),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC response for WorktreePrune: {other:?}"
            ))),
        }
    }

    pub async fn list_sessions(&self) -> Result<Vec<DaemonSessionSummary>, DaemonError> {
        match self.request(&IpcRequest::ListSessions).await? {
            IpcResponse::Sessions { sessions } => Ok(sessions),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC response for ListSessions: {other:?}"
            ))),
        }
    }

    pub async fn subscribe_session(
        &self,
        target: impl Into<String>,
    ) -> Result<(DaemonSessionSnapshot, DaemonSessionEventStream), DaemonError> {
        let mut stream = UnixStream::connect(&self.socket_path).await?;
        write_ndjson_frame(
            &mut stream,
            &IpcRequest::SubscribeSession {
                target: target.into(),
            },
        )
        .await?;
        let mut reader = BufReader::new(stream);
        let first = read_ndjson_frame::<_, IpcResponse>(&mut reader)
            .await?
            .ok_or_else(|| {
                DaemonError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "daemon closed SubscribeSession socket before initial Snapshot",
                ))
            })?;
        match first {
            IpcResponse::Snapshot { snapshot } => {
                Ok((*snapshot, DaemonSessionEventStream { reader }))
            }
            IpcResponse::Error { code, message } => Err(map_ipc_error(&code, message)),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected initial frame for SubscribeSession: {other:?}"
            ))),
        }
    }

    pub async fn steer_session(
        &self,
        target: impl Into<String>,
        text: impl Into<String>,
    ) -> Result<DaemonSteerReport, DaemonError> {
        match self
            .request(&IpcRequest::SteerSession {
                target: target.into(),
                text: text.into(),
            })
            .await?
        {
            IpcResponse::SessionSteered { report } => Ok(report),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC response for SteerSession: {other:?}"
            ))),
        }
    }

    pub async fn interrupt_session(
        &self,
        target: impl Into<String>,
    ) -> Result<(String, bool), DaemonError> {
        match self
            .request(&IpcRequest::InterruptSession {
                target: target.into(),
            })
            .await?
        {
            IpcResponse::SessionInterrupted {
                session_id,
                was_running,
            } => Ok((session_id, was_running)),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC response for InterruptSession: {other:?}"
            ))),
        }
    }

    pub async fn release_session_lease(
        &self,
        target: impl Into<String>,
    ) -> Result<SessionLeaseRelease, DaemonError> {
        match self
            .request(&IpcRequest::ReleaseSessionLease {
                target: target.into(),
            })
            .await?
        {
            IpcResponse::LeaseReleased { release } => Ok(release),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC response for ReleaseSessionLease: {other:?}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use pi_plugin::PrepareError;
    use pi_plugin::channel::{
        ChannelPluginDriver, ChannelPluginFactory, ChannelPrincipal, InboundEnvelope, InboundKind,
        ReplyPolicy, ThreadKey,
    };

    use super::*;
    use crate::{
        DaemonEngine, DaemonEngineOptions, DaemonSessionHost, DaemonStore, DurableInbox,
        HostClaimOutcome, InboxClaim, LiveEventSink, LocalWebhookChannelPlugin,
        LocalWebhookOptions, PairingService, PrivateDaemonDir,
    };

    #[derive(Default)]
    struct RecordingHost {
        recovered_flags: Mutex<Vec<(String, bool)>>,
        live_sink: Mutex<Option<LiveEventSink>>,
    }

    impl RecordingHost {
        fn emit(&self, ev: DaemonLiveEvent) {
            if let Some(ref sink) = *self.live_sink.lock().unwrap() {
                sink(ev);
            }
        }
    }

    #[async_trait]
    impl DaemonSessionHost for RecordingHost {
        fn set_live_event_sink(&self, sink: Option<LiveEventSink>) {
            *self.live_sink.lock().unwrap() = sink;
        }

        async fn execute_claim(&self, claim: InboxClaim) -> Result<HostClaimOutcome, DaemonError> {
            self.recovered_flags
                .lock()
                .unwrap()
                .push((claim.event_id.clone(), claim.recovered_from_crash));
            Ok(HostClaimOutcome {
                claim_id: claim.claim_id,
                thread: claim.thread,
                session_id: "sess-recovered-1".to_owned(),
                session_jsonl_path: Some(PathBuf::from("/tmp/sess-recovered-1.jsonl")),
                active_cwd: PathBuf::from("/tmp"),
                active_workspace: Some("checkout".to_owned()),
                deferred_for_approval: false,
                diagnostics: Vec::new(),
            })
        }

        async fn evict_idle_sessions(&self) -> usize {
            0
        }

        fn active_in_memory_session_count(&self) -> usize {
            1
        }

        fn thread_for_session(&self, session_id: &str) -> Option<ThreadKey> {
            (session_id == "sess-recovered-1").then(|| ThreadKey::new("feishu", "dm-owner"))
        }

        async fn list_sessions(
            &self,
            now_ms: i64,
        ) -> Result<Vec<DaemonSessionSummary>, DaemonError> {
            Ok(vec![DaemonSessionSummary {
                session_id: "sess-recovered-1".to_owned(),
                thread: ThreadKey::new("feishu", "dm-owner"),
                workspace: Some("checkout".to_owned()),
                cwd: PathBuf::from("/tmp/wt"),
                worktree_path: Some(PathBuf::from("/tmp/wt")),
                branch: Some("pi/sess-rec".to_owned()),
                session_jsonl_path: PathBuf::from("/tmp/sess-recovered-1.jsonl"),
                is_guest_oncall: false,
                is_running: false,
                in_memory: true,
                pending_approvals: 0,
                updated_at_ms: now_ms,
            }])
        }

        async fn session_snapshot(
            &self,
            target: &str,
            _now_ms: i64,
        ) -> Result<DaemonSessionSnapshot, DaemonError> {
            if target != "sess-recovered-1" && target != "latest" {
                return Err(DaemonError::InvalidInput(format!(
                    "unknown session: {target}"
                )));
            }
            Ok(DaemonSessionSnapshot {
                session_id: "sess-recovered-1".to_owned(),
                thread: ThreadKey::new("feishu", "dm-owner"),
                workspace: Some("checkout".to_owned()),
                cwd: PathBuf::from("/tmp/wt"),
                worktree_path: Some(PathBuf::from("/tmp/wt")),
                branch: Some("pi/sess-rec".to_owned()),
                session_jsonl_path: PathBuf::from("/tmp/sess-recovered-1.jsonl"),
                is_running: true,
                in_memory: true,
                messages: Vec::new(),
                pending_approvals: Vec::new(),
            })
        }

        async fn steer_or_resolve_idle_session(
            &self,
            target: &str,
            _text: &str,
        ) -> Result<(String, ThreadKey, bool), DaemonError> {
            if target != "sess-recovered-1" {
                return Err(DaemonError::InvalidInput(format!(
                    "unknown session: {target}"
                )));
            }
            Ok((
                "sess-recovered-1".to_owned(),
                ThreadKey::new("feishu", "dm-owner"),
                true,
            ))
        }

        async fn interrupt_session(&self, target: &str) -> Result<(String, bool), DaemonError> {
            if target != "sess-recovered-1" {
                return Err(DaemonError::InvalidInput(format!(
                    "unknown session: {target}"
                )));
            }
            Ok(("sess-recovered-1".to_owned(), true))
        }

        async fn release_session_lease(
            &self,
            target: &str,
        ) -> Result<SessionLeaseRelease, DaemonError> {
            if target != "sess-recovered-1" {
                return Err(DaemonError::InvalidInput(format!(
                    "unknown session: {target}"
                )));
            }
            Ok(SessionLeaseRelease {
                session_id: "sess-recovered-1".to_owned(),
                thread: ThreadKey::new("feishu", "dm-owner"),
                session_jsonl_path: PathBuf::from("/tmp/sess-recovered-1.jsonl"),
                cwd: PathBuf::from("/tmp/wt"),
                worktree_path: Some(PathBuf::from("/tmp/wt")),
                branch: Some("pi/sess-rec".to_owned()),
            })
        }

        async fn handoff_session(
            &self,
            thread: &ThreadKey,
            session_id_or_path: &str,
        ) -> Result<DaemonHandoffReport, DaemonError> {
            Ok(DaemonHandoffReport {
                session_id: session_id_or_path.to_owned(),
                thread: thread.clone(),
                session_jsonl_path: PathBuf::from("/tmp/adopted.jsonl"),
            })
        }

        fn list_worktrees(&self) -> Result<Vec<DaemonWorktreeInfo>, DaemonError> {
            Ok(Vec::new())
        }

        fn prune_worktrees(
            &self,
            _max_idle_ms: i64,
        ) -> Result<Vec<DaemonWorktreeInfo>, DaemonError> {
            Ok(Vec::new())
        }

        async fn shutdown(&self) -> Result<(), DaemonError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn daemon_reclaims_stale_socket_file_when_lock_is_unheld_and_refuses_second_live_daemon()
    {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let agent_dir = sandbox.path().join("agent");

        // 1. Seed a prior crashed daemon state: an orphaned `'claimed'` Inbox lease + a stale `daemon.sock`
        //    file left behind after `SIGKILL` (with `daemon.lock` now unheld!).
        let orphaned_event_id = {
            let dir = PrivateDaemonDir::open(&agent_dir).expect("open initial daemon dir");
            let store = DaemonStore::open(&dir).expect("open initial store");
            let pairing = PairingService::new(store.clone());
            let inbox = DurableInbox::new(store, pairing.clone());
            let thread = ThreadKey::new("feishu", "dm-owner");
            pairing
                .bind_owner("feishu", "owner-alice", &thread, true, 1_000)
                .expect("bind owner");
            inbox
                .admit(
                    InboundEnvelope::new(
                        thread,
                        ChannelPrincipal::new("owner-alice"),
                        InboundKind::Prompt {
                            text: "Interrupted before crash".to_owned(),
                            attachments: Vec::new(),
                            workspace_hint: None,
                            reply_policy: ReplyPolicy::Conversational,
                        },
                    )
                    .with_dedupe_key("crash-msg-1"),
                    1_500,
                )
                .expect("admit pre-crash prompt");
            let claimed = inbox
                .claim_next_ready(1_500, 4)
                .expect("claim pre-crash prompt")
                .expect("claim exists");
            assert!(!claimed.recovered_from_crash);

            // Leave behind a dummy `daemon.sock` file simulating an unclean SIGKILL exit.
            std::fs::write(dir.socket_path(), b"stale-socket-placeholder")
                .expect("write dummy stale daemon.sock");
            claimed.event_id
        };

        let sock_path = agent_dir.join("daemon").join("daemon.sock");
        assert!(sock_path.exists(), "stale daemon.sock must exist pre-bind");

        // 2. First `DaemonEngine::bind` acquires `daemon.lock` FIRST, reclaims stale `daemon.sock`,
        //    binds `UnixListener` with `0600` permissions, and recovers the orphaned `Running` claim!
        let host = Arc::new(RecordingHost::default());
        let host_for_first: Arc<dyn DaemonSessionHost> = host.clone();
        let bound = DaemonEngine::bind(&agent_dir, DaemonEngineOptions::default(), move |_store| {
            Ok((
                Arc::new(ChannelPluginDriver::empty()),
                Arc::clone(&host_for_first),
                None,
            ))
        })
        .expect("first DaemonEngine::bind must reclaim stale socket and succeed");
        assert_eq!(bound.recovered_claims(), 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt, PermissionsExt};
            let meta =
                std::fs::symlink_metadata(bound.socket_path()).expect("stat live daemon.sock");
            assert!(
                meta.file_type().is_socket(),
                "reclaimed daemon.sock must be a bound Unix domain socket"
            );
            assert_eq!(
                meta.permissions().mode() & 0o777,
                0o600,
                "daemon.sock must enforce 0600 permissions"
            );
        }

        // 3. While the first daemon is live, a second `DaemonEngine::bind` MUST fail with `AlreadyRunning`
        //    BEFORE unlinking or disturbing the first daemon's active `daemon.sock`!
        let second_attempt =
            DaemonEngine::bind(&agent_dir, DaemonEngineOptions::default(), |_store| {
                Ok((
                    Arc::new(ChannelPluginDriver::empty()),
                    Arc::new(RecordingHost::default()),
                    None,
                ))
            });
        assert!(
            matches!(second_attempt, Err(DaemonError::AlreadyRunning { .. })),
            "second live DaemonEngine::bind must return AlreadyRunning, got: {second_attempt:?}"
        );

        // 4. Spawn the bound engine and verify `Status` works over `daemon.sock` (proving the second
        //    failed bind did NOT unlink the live socket!) and the recovered claim executes with `recovered_from_crash == true`.
        let client = DaemonIpcClient::for_agent_dir(&agent_dir);
        let running = bound.spawn();
        let status = client
            .status()
            .await
            .expect("query Status over reclaimed daemon.sock");
        assert_eq!(status.pid, std::process::id());

        for _ in 0..50 {
            if !host.recovered_flags.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            host.recovered_flags.lock().unwrap().as_slice(),
            &[(orphaned_event_id, true)]
        );

        client.stop().await.expect("send Stop over IPC");
        running.stop_and_join().await.expect("clean daemon stop");
        assert!(
            !sock_path.exists(),
            "clean shutdown must unlink daemon.sock while holding daemon.lock"
        );
    }

    #[tokio::test]
    async fn ipc_supports_atomic_reload_rollback_live_session_subscription_and_takeover_release() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let agent_dir = sandbox.path().join("agent");
        let host = Arc::new(RecordingHost::default());
        let host_dyn: Arc<dyn DaemonSessionHost> = host.clone();

        let reload_should_fail = Arc::new(Mutex::new(true));
        let reload_flag = Arc::clone(&reload_should_fail);
        let options = DaemonEngineOptions {
            channel_reload_fn: Some(Arc::new(move |_ctx| {
                if *reload_flag.lock().unwrap() {
                    Ok(vec![ChannelPluginFactory::new(|_ctx| {
                        Err(PrepareError::InvalidOptions(
                            "bad candidate config".to_owned(),
                        ))
                    })])
                } else {
                    let plugin = LocalWebhookChannelPlugin::new(LocalWebhookOptions::loopback(
                        "reloaded-secret",
                    ))
                    .map_err(|e| e.to_string())?;
                    Ok(vec![ChannelPluginFactory::pinned(Arc::new(plugin))])
                }
            })),
            ..DaemonEngineOptions::default()
        };

        let initial_webhook = Arc::new(
            LocalWebhookChannelPlugin::new(LocalWebhookOptions::loopback("initial-secret"))
                .unwrap(),
        );
        let initial_driver = Arc::new(ChannelPluginDriver::new(vec![initial_webhook]).unwrap());

        let bound = DaemonEngine::bind(&agent_dir, options, move |_store| {
            Ok((Arc::clone(&initial_driver), Arc::clone(&host_dyn), None))
        })
        .expect("bind engine");
        let running = bound.spawn();
        let client = DaemonIpcClient::for_agent_dir(&agent_dir);

        // 1. Failed reload preserves active generation 1 and channel `local-webhook`.
        let failed_reload = client.reload().await;
        assert!(failed_reload.is_err(), "invalid candidate reload must fail");
        let status_after_fail = client.status().await.unwrap();
        assert_eq!(status_after_fail.channel_generation, 1);
        assert_eq!(status_after_fail.active_channels, vec!["local-webhook"]);

        // 2. Valid reload swaps atomically to generation 2.
        *reload_should_fail.lock().unwrap() = false;
        let reloaded = client.reload().await.expect("valid reload succeeds");
        assert_eq!(reloaded.channel_generation, 2);
        assert_eq!(reloaded.active_channels, vec!["local-webhook"]);

        // 3. Pair, ListSessions, SubscribeSession (Snapshot + LiveEvent + clean detach), Steer, Interrupt, ReleaseSessionLease.
        let paired = client
            .pair(Some("feishu".to_owned()), false, None)
            .await
            .unwrap();
        assert_eq!(paired.issued_code.as_deref().map(str::len), Some(6));

        let sessions = client.list_sessions().await.unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "sess-recovered-1");

        let (snapshot, mut stream) = client.subscribe_session("sess-recovered-1").await.unwrap();
        assert_eq!(snapshot.session_id, "sess-recovered-1");
        assert_eq!(snapshot.branch.as_deref(), Some("pi/sess-rec"));

        host.emit(DaemonLiveEvent::TextDelta {
            session_id: "other-session".to_owned(),
            delta: "filtered-out".to_owned(),
        });
        host.emit(DaemonLiveEvent::TextDelta {
            session_id: "sess-recovered-1".to_owned(),
            delta: "hello-attached-tui".to_owned(),
        });

        let ev = tokio::time::timeout(Duration::from_secs(2), stream.next_event())
            .await
            .expect("live event timeout")
            .expect("next_event ok")
            .expect("event present");
        assert_eq!(
            ev,
            DaemonLiveEvent::TextDelta {
                session_id: "sess-recovered-1".to_owned(),
                delta: "hello-attached-tui".to_owned(),
            }
        );
        drop(stream); // Clean detach leaves daemon alive!

        let steered = client
            .steer_session("sess-recovered-1", "focus on root cause")
            .await
            .unwrap();
        assert!(steered.steered_live_run);

        let (interrupted_id, was_running) =
            client.interrupt_session("sess-recovered-1").await.unwrap();
        assert_eq!(interrupted_id, "sess-recovered-1");
        assert!(was_running);

        let release = client
            .release_session_lease("sess-recovered-1")
            .await
            .unwrap();
        assert_eq!(release.session_id, "sess-recovered-1");
        assert_eq!(release.branch.as_deref(), Some("pi/sess-rec"));

        client.stop().await.unwrap();
        running.stop_and_join().await.unwrap();
    }

    #[derive(Clone)]
    enum ScriptedClaimBehavior {
        TransientErr(&'static str),
        InvalidInputErr(&'static str),
        Panic(&'static str),
        Succeed,
    }

    struct FailingThenRecoveringHost {
        behaviors: Mutex<std::collections::VecDeque<ScriptedClaimBehavior>>,
        succeeded_dedupe_keys: Mutex<Vec<(ThreadKey, Option<String>)>>,
    }

    #[async_trait]
    impl DaemonSessionHost for FailingThenRecoveringHost {
        async fn execute_claim(&self, claim: InboxClaim) -> Result<HostClaimOutcome, DaemonError> {
            let next = self
                .behaviors
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(ScriptedClaimBehavior::Succeed);
            match next {
                ScriptedClaimBehavior::TransientErr(msg) => {
                    Err(DaemonError::TransientStorage(msg.to_owned()))
                }
                ScriptedClaimBehavior::InvalidInputErr(msg) => {
                    Err(DaemonError::InvalidInput(msg.to_owned()))
                }
                ScriptedClaimBehavior::Panic(msg) => panic!("{msg}"),
                ScriptedClaimBehavior::Succeed => {
                    let dedupe = claim
                        .envelopes
                        .first()
                        .and_then(|env| env.dedupe_key.clone());
                    self.succeeded_dedupe_keys
                        .lock()
                        .unwrap()
                        .push((claim.thread.clone(), dedupe));
                    Ok(HostClaimOutcome {
                        claim_id: claim.claim_id,
                        thread: claim.thread,
                        session_id: "sess-after-failures".to_owned(),
                        session_jsonl_path: None,
                        active_cwd: PathBuf::from("/tmp"),
                        active_workspace: None,
                        deferred_for_approval: false,
                        diagnostics: Vec::new(),
                    })
                }
            }
        }

        async fn evict_idle_sessions(&self) -> usize {
            0
        }

        fn active_in_memory_session_count(&self) -> usize {
            0
        }

        fn thread_for_session(&self, _session_id: &str) -> Option<ThreadKey> {
            None
        }

        async fn list_sessions(
            &self,
            _now_ms: i64,
        ) -> Result<Vec<DaemonSessionSummary>, DaemonError> {
            Ok(Vec::new())
        }

        async fn session_snapshot(
            &self,
            target: &str,
            _now_ms: i64,
        ) -> Result<DaemonSessionSnapshot, DaemonError> {
            Err(DaemonError::InvalidInput(format!(
                "unknown session: {target}"
            )))
        }

        async fn steer_or_resolve_idle_session(
            &self,
            target: &str,
            _text: &str,
        ) -> Result<(String, ThreadKey, bool), DaemonError> {
            Err(DaemonError::InvalidInput(format!(
                "unknown session: {target}"
            )))
        }

        async fn interrupt_session(&self, target: &str) -> Result<(String, bool), DaemonError> {
            Err(DaemonError::InvalidInput(format!(
                "unknown session: {target}"
            )))
        }

        async fn release_session_lease(
            &self,
            target: &str,
        ) -> Result<SessionLeaseRelease, DaemonError> {
            Err(DaemonError::InvalidInput(format!(
                "unknown session: {target}"
            )))
        }

        async fn handoff_session(
            &self,
            thread: &ThreadKey,
            session_id_or_path: &str,
        ) -> Result<DaemonHandoffReport, DaemonError> {
            Ok(DaemonHandoffReport {
                session_id: session_id_or_path.to_owned(),
                thread: thread.clone(),
                session_jsonl_path: PathBuf::from("/tmp/handoff.jsonl"),
            })
        }

        fn list_worktrees(&self) -> Result<Vec<DaemonWorktreeInfo>, DaemonError> {
            Ok(Vec::new())
        }

        fn prune_worktrees(
            &self,
            _max_idle_ms: i64,
        ) -> Result<Vec<DaemonWorktreeInfo>, DaemonError> {
            Ok(Vec::new())
        }

        async fn shutdown(&self) -> Result<(), DaemonError> {
            Ok(())
        }
    }

    struct OneShotTimerSource {
        job: Mutex<Option<crate::DueTimerJob>>,
    }

    impl crate::DueTimerSource for OneShotTimerSource {
        fn claim_due(&self, _now_ms: i64) -> Result<Vec<crate::DueTimerJob>, DaemonError> {
            Ok(self.job.lock().unwrap().take().into_iter().collect())
        }
    }

    #[tokio::test]
    async fn daemon_engine_settles_failed_and_panicking_claims_without_deadlocking_thread_or_pool()
    {
        let sandbox = tempfile::tempdir().expect("tempdir");
        let agent_dir = sandbox.path().join("agent");

        // Pre-seed 5 prompts (>= max_concurrent_runs = 4), including 3 consecutive failures on
        // `same_thread` (TransientStorage, InvalidInput, and a task panic!) plus 2 failures on
        // distinct threads, and a due one-shot timer lease so timer settlement on error is also verified.
        let same_thread = ThreadKey::new("feishu", "dm-same-thread");
        let inbox_handle = {
            let dir = PrivateDaemonDir::open(&agent_dir).expect("open daemon dir");
            let store = DaemonStore::open(&dir).expect("open store");
            let pairing = PairingService::new(store.clone());
            let inbox = DurableInbox::new(store, pairing);

            for (idx, thread) in [
                same_thread.clone(),
                same_thread.clone(),
                same_thread.clone(),
                ThreadKey::new("feishu", "dm-other-1"),
                ThreadKey::new("feishu", "dm-other-2"),
            ]
            .into_iter()
            .enumerate()
            {
                let env = InboundEnvelope::new(
                    thread,
                    ChannelPrincipal::new("owner-1").with_verified_owner(true),
                    InboundKind::Prompt {
                        text: format!("failing prompt {idx}"),
                        attachments: Vec::new(),
                        workspace_hint: None,
                        reply_policy: ReplyPolicy::Conversational,
                    },
                )
                .with_dedupe_key(format!("dedupe-fail-{idx}"));
                inbox.admit_trusted(env, 10 + idx as i64).unwrap();
            }
            inbox
        };

        let settled_timer_outcome: Arc<Mutex<Option<crate::TimerRunOutcome>>> =
            Arc::new(Mutex::new(None));
        let settled_timer_clone = Arc::clone(&settled_timer_outcome);
        let timer_source: Arc<dyn crate::DueTimerSource> = Arc::new(OneShotTimerSource {
            job: Mutex::new(Some(
                crate::DueTimerJob::new("run-fail-1", "job-fail-1", "failing-job", "timer wake")
                    .with_on_settle(move |outcome| {
                        *settled_timer_clone.lock().unwrap() = Some(outcome);
                        Ok(())
                    }),
            )),
        });

        let host = Arc::new(FailingThenRecoveringHost {
            behaviors: Mutex::new(
                vec![
                    ScriptedClaimBehavior::TransientErr("simulated transient LLM failure 1"),
                    ScriptedClaimBehavior::InvalidInputErr("simulated stale approval decision"),
                    ScriptedClaimBehavior::Panic("simulated host task panic"),
                    ScriptedClaimBehavior::TransientErr("simulated aborted run 4"),
                    ScriptedClaimBehavior::TransientErr("simulated transient failure 5"),
                    ScriptedClaimBehavior::TransientErr("simulated timer run failure 6"),
                ]
                .into(),
            ),
            succeeded_dedupe_keys: Mutex::new(Vec::new()),
        });
        let host_dyn: Arc<dyn DaemonSessionHost> = host.clone();

        let options = DaemonEngineOptions {
            max_concurrent_runs: 4,
            idle_check_interval: Duration::from_millis(10),
            timer_tick_interval: Duration::from_millis(10),
            outbox_dispatch_interval: Duration::from_millis(15),
            ..DaemonEngineOptions::default()
        };
        let driver = Arc::new(ChannelPluginDriver::new(Vec::new()).unwrap());

        let bound = DaemonEngine::bind(&agent_dir, options, move |store| {
            let pairing = PairingService::new(store.clone());
            let inbox = DurableInbox::new(store.clone(), pairing);
            let ticker = crate::GlobalTimerTicker::new(Arc::clone(&timer_source), inbox);
            Ok((Arc::clone(&driver), Arc::clone(&host_dyn), Some(ticker)))
        })
        .expect("bind engine");
        let running = bound.spawn();
        let client = DaemonIpcClient::for_agent_dir(&agent_dir);

        // Wait for all 6 failing claims (5 prompts + 1 timer) to run and settle cleanly.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let status = client.status().await.expect("status");
            if status.inbox.pending == 0 && status.inbox.claimed == 0 && status.inbox.completed == 6
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for failed claims to settle; status={status:?}"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // Verify the failed timer's lease was also settled by `DaemonEngine` (no leaked timer lease).
        let timer_outcome = settled_timer_outcome
            .lock()
            .unwrap()
            .clone()
            .expect("failed timer lease must be settled");
        assert!(
            timer_outcome.error.is_some(),
            "settled timer outcome must record failure: {timer_outcome:?}"
        );

        // Now enqueue a follow-up prompt on `same_thread` (which failed 3 times including a panic!)
        // and verify it claims, executes, and completes cleanly with `status.inbox.claimed == 0`.
        let recovery_env = InboundEnvelope::new(
            same_thread.clone(),
            ChannelPrincipal::new("owner-1").with_verified_owner(true),
            InboundKind::Prompt {
                text: "follow-up prompt after 6 failures".to_owned(),
                attachments: Vec::new(),
                workspace_hint: None,
                reply_policy: ReplyPolicy::Conversational,
            },
        )
        .with_dedupe_key("dedupe-after-failures-ok");
        inbox_handle
            .admit_trusted(recovery_env, 10_000)
            .expect("admit follow-up prompt");

        let ok_deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let status = client.status().await.expect("status after recovery prompt");
            if status.inbox.pending == 0 && status.inbox.claimed == 0 && status.inbox.completed == 7
            {
                break;
            }
            assert!(
                std::time::Instant::now() < ok_deadline,
                "follow-up prompt on same ThreadKey deadlocked or did not complete; status={status:?}"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        assert_eq!(
            *host.succeeded_dedupe_keys.lock().unwrap(),
            vec![(same_thread, Some("dedupe-after-failures-ok".to_owned()))]
        );

        client.stop().await.unwrap();
        running.stop_and_join().await.unwrap();
    }

    struct ApprovalTicketCheckingHost {
        approvals: crate::ApprovalService,
        verified_grants: Mutex<Vec<String>>,
        race_errors: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl DaemonSessionHost for ApprovalTicketCheckingHost {
        async fn execute_claim(&self, claim: InboxClaim) -> Result<HostClaimOutcome, DaemonError> {
            for env in &claim.envelopes {
                if let InboundKind::ApprovalDecision {
                    approval_id,
                    decision,
                    actor_id,
                } = &env.kind
                {
                    match self.approvals.resolve_or_load_for_claim(
                        approval_id,
                        decision.clone(),
                        actor_id,
                        &claim.event_id,
                        claim.recovered_from_crash,
                        claim.claimed_at_ms,
                    ) {
                        Ok(res) => {
                            if let Some(grant) = res.grant {
                                self.verified_grants.lock().unwrap().push(grant.approval_id);
                            }
                        }
                        Err(err) => {
                            self.race_errors.lock().unwrap().push(err.to_string());
                            return Err(err);
                        }
                    }
                }
            }
            Ok(HostClaimOutcome {
                claim_id: claim.claim_id,
                thread: claim.thread,
                session_id: "sess-approval-race".to_owned(),
                session_jsonl_path: None,
                active_cwd: PathBuf::from("/tmp"),
                active_workspace: None,
                deferred_for_approval: false,
                diagnostics: Vec::new(),
            })
        }

        async fn evict_idle_sessions(&self) -> usize {
            0
        }

        fn active_in_memory_session_count(&self) -> usize {
            0
        }

        fn thread_for_session(&self, _session_id: &str) -> Option<ThreadKey> {
            None
        }

        async fn list_sessions(
            &self,
            _now_ms: i64,
        ) -> Result<Vec<DaemonSessionSummary>, DaemonError> {
            Ok(Vec::new())
        }

        async fn session_snapshot(
            &self,
            target: &str,
            _now_ms: i64,
        ) -> Result<DaemonSessionSnapshot, DaemonError> {
            Err(DaemonError::InvalidInput(format!(
                "unknown session: {target}"
            )))
        }

        async fn steer_or_resolve_idle_session(
            &self,
            target: &str,
            _text: &str,
        ) -> Result<(String, ThreadKey, bool), DaemonError> {
            Err(DaemonError::InvalidInput(format!(
                "unknown session: {target}"
            )))
        }

        async fn interrupt_session(&self, target: &str) -> Result<(String, bool), DaemonError> {
            Err(DaemonError::InvalidInput(format!(
                "unknown session: {target}"
            )))
        }

        async fn release_session_lease(
            &self,
            target: &str,
        ) -> Result<SessionLeaseRelease, DaemonError> {
            Err(DaemonError::InvalidInput(format!(
                "unknown session: {target}"
            )))
        }

        async fn handoff_session(
            &self,
            thread: &ThreadKey,
            session_id_or_path: &str,
        ) -> Result<DaemonHandoffReport, DaemonError> {
            Ok(DaemonHandoffReport {
                session_id: session_id_or_path.to_owned(),
                thread: thread.clone(),
                session_jsonl_path: PathBuf::from("/tmp/handoff.jsonl"),
            })
        }

        fn list_worktrees(&self) -> Result<Vec<DaemonWorktreeInfo>, DaemonError> {
            Ok(Vec::new())
        }

        fn prune_worktrees(
            &self,
            _max_idle_ms: i64,
        ) -> Result<Vec<DaemonWorktreeInfo>, DaemonError> {
            Ok(Vec::new())
        }

        async fn shutdown(&self) -> Result<(), DaemonError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn resolve_and_wake_approval_commits_wake_ticket_atomically_with_inbox_row() {
        let sandbox = tempfile::tempdir().expect("tempdir");
        let agent_dir = sandbox.path().join("agent");

        // Seed 12 pending approvals across distinct threads and race `client.approve(...)`
        // against a 1ms scheduler poll interval so any split transaction between `inbox_events`
        // insertion and `approval_wake_ticket:<id>` creation would fail `resolve_or_load_for_claim`.
        let approval_ids = {
            let dir = PrivateDaemonDir::open(&agent_dir).expect("open dir");
            let store = DaemonStore::open(&dir).expect("open store");
            let pairing = PairingService::new(store.clone());
            let outbox = crate::DurableOutbox::new(store.clone(), pairing);
            let approvals = crate::ApprovalService::new(store, outbox);

            let now_ms = pi_utils::time::unix_timestamp_ms();
            let mut ids = Vec::new();
            for idx in 0..12 {
                let thread = ThreadKey::new("feishu", format!("dm-race-{idx}"));
                let run_ctx =
                    crate::RunOutboxContext::conversational(thread.clone()).with_now_ms(now_ms);
                let args_val = serde_json::json!({ "command": format!("sh deploy-{idx}.sh") });
                let canonical_json = crate::canonical_json_string(&args_val);
                let canonical_hash = crate::canonical_args_hash(&args_val);
                let (pending, _card) = approvals
                    .defer_and_enqueue(crate::approval_gate::DeferApprovalParams {
                        session_id: &format!("sess-race-{idx}"),
                        run_id: &format!("run-race-{idx}"),
                        tool_call_id: &format!("tc-race-{idx}"),
                        tool_name: "bash",
                        canonical_args_json: canonical_json,
                        canonical_args_hash: canonical_hash,
                        summary: format!("execute sh deploy-{idx}.sh"),
                        run_ctx: Some(&run_ctx),
                        fallback_target: &crate::OutboxTarget::Thread { thread },
                        fallback_workspace: None,
                        now_ms,
                    })
                    .expect("seed pending approval");
                ids.push(pending.approval_id);
            }
            ids
        };

        let options = DaemonEngineOptions {
            max_concurrent_runs: 4,
            idle_check_interval: Duration::from_millis(1),
            timer_tick_interval: Duration::from_millis(10),
            outbox_dispatch_interval: Duration::from_millis(10),
            ..DaemonEngineOptions::default()
        };
        let driver = Arc::new(ChannelPluginDriver::new(Vec::new()).unwrap());
        let host_slot: Arc<Mutex<Option<Arc<ApprovalTicketCheckingHost>>>> =
            Arc::new(Mutex::new(None));
        let host_slot_init = Arc::clone(&host_slot);

        let bound = DaemonEngine::bind(&agent_dir, options, move |store| {
            let pairing = PairingService::new(store.clone());
            let outbox = crate::DurableOutbox::new(store.clone(), pairing);
            let approvals = crate::ApprovalService::new(store.clone(), outbox);
            let host = Arc::new(ApprovalTicketCheckingHost {
                approvals,
                verified_grants: Mutex::new(Vec::new()),
                race_errors: Mutex::new(Vec::new()),
            });
            *host_slot_init.lock().unwrap() = Some(Arc::clone(&host));
            let host_dyn: Arc<dyn DaemonSessionHost> = host;
            Ok((Arc::clone(&driver), host_dyn, None))
        })
        .expect("bind engine");
        let running = bound.spawn();
        let client = DaemonIpcClient::for_agent_dir(&agent_dir);

        for id in &approval_ids {
            let (res, receipt) = client
                .approve(id, Some("cli:owner".to_owned()))
                .await
                .expect("IPC approve must succeed");
            assert!(res.grant.is_some());
            assert!(receipt.is_some());

            // Duplicate IPC approve on already-approved ID fails cleanly without poisoning state.
            let dup = client.approve(id, Some("cli:owner".to_owned())).await;
            assert!(dup.is_err());
        }

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let status = client.status().await.unwrap();
            if status.inbox.pending == 0
                && status.inbox.claimed == 0
                && status.inbox.completed == approval_ids.len()
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for all approval wakes; status={status:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let host = host_slot.lock().unwrap().clone().unwrap();
        assert!(
            host.race_errors.lock().unwrap().is_empty(),
            "unexpected wake-ticket race errors: {:?}",
            *host.race_errors.lock().unwrap()
        );
        assert_eq!(
            host.verified_grants.lock().unwrap().len(),
            approval_ids.len()
        );

        client.stop().await.unwrap();
        running.stop_and_join().await.unwrap();
    }

    #[test]
    fn snapshot_and_message_added_roundtrip_messages_with_tool_calls_over_ndjson() {
        use pi_core::{
            AssistantMessage, ContentBlock, ModelId, ProviderId, StopReason, TextContent, ToolCall,
            ToolCallId, Usage, UserMessage,
        };
        use serde_json::value::RawValue;

        let assistant = Message::assistant(AssistantMessage {
            duration_ms: Some(42),
            thinking_level: None,
            provider_thinking_level: None,
            content: vec![
                ContentBlock::Text(TextContent::new("running git status")),
                ContentBlock::ToolCall(ToolCall {
                    id: ToolCallId::from("call-1"),
                    name: "bash".to_owned(),
                    arguments: Arc::from(
                        RawValue::from_string(r#"{"command":"git status"}"#.to_owned()).unwrap(),
                    ),
                    thought_signature: None,
                    namespace: None,
                }),
            ],
            api: "openai-completions".to_owned(),
            provider: ProviderId::from("openai"),
            model: ModelId::from("gpt-4o"),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            error_message: None,
            deferred: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp_ms: 100,
        });

        let snap_frame = IpcResponse::Snapshot {
            snapshot: Box::new(DaemonSessionSnapshot {
                session_id: "sess-1".to_owned(),
                thread: ThreadKey::new("feishu", "oc_1"),
                workspace: Some("ws".to_owned()),
                cwd: PathBuf::from("/tmp/wt"),
                worktree_path: Some(PathBuf::from("/tmp/wt")),
                branch: Some("pi/123".to_owned()),
                session_jsonl_path: PathBuf::from("/tmp/sess-1.jsonl"),
                is_running: true,
                in_memory: true,
                messages: vec![
                    Message::User(UserMessage::text("check status", 90)),
                    assistant.clone(),
                ],
                pending_approvals: Vec::new(),
            }),
        };
        let encoded_snap = serde_json::to_vec(&snap_frame).unwrap();
        let decoded_snap: IpcResponse = serde_json::from_slice(&encoded_snap).unwrap();
        assert_eq!(decoded_snap, snap_frame);

        let live_frame = IpcResponse::LiveEvent {
            event: Box::new(DaemonLiveEvent::MessageAdded {
                session_id: "sess-1".to_owned(),
                message: Box::new(assistant),
            }),
        };
        let encoded_live = serde_json::to_vec(&live_frame).unwrap();
        let decoded_live: IpcResponse = serde_json::from_slice(&encoded_live).unwrap();
        assert_eq!(decoded_live, live_frame);
    }

    #[tokio::test]
    async fn silent_reject_closes_approval_and_notifies_attach_without_waking_inbox() {
        // Backward compatibility: older clients omitting `wake` default to `wake = true`.
        let legacy_reject: IpcRequest =
            serde_json::from_str(r#"{"type":"reject","approvalId":"appr-legacy"}"#).unwrap();
        assert_eq!(
            legacy_reject,
            IpcRequest::Reject {
                approval_id: "appr-legacy".to_owned(),
                reason: None,
                actor_id: None,
                wake: true,
            }
        );

        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        let daemon_dir = PrivateDaemonDir::open(&agent_dir).unwrap();
        let store = DaemonStore::open(&daemon_dir).unwrap();

        let pairing = PairingService::new(store.clone());
        let outbox = crate::DurableOutbox::new(store.clone(), pairing);
        let approvals = crate::ApprovalService::new(store.clone(), outbox);
        let now_ms = pi_utils::time::unix_timestamp_ms();
        let thread = ThreadKey::new("local-webhook", "chat-1");
        let run_ctx = crate::RunOutboxContext::conversational(thread.clone()).with_now_ms(now_ms);
        let args_val = serde_json::json!({ "code": "1 + 1" });
        let (pending, _card) = approvals
            .defer_and_enqueue(crate::approval_gate::DeferApprovalParams {
                session_id: "sess-stale",
                run_id: "run-stale",
                tool_call_id: "tc-stale",
                tool_name: "codemode",
                canonical_args_json: crate::canonical_json_string(&args_val),
                canonical_args_hash: crate::canonical_args_hash(&args_val),
                summary: "stale codemode check".to_owned(),
                run_ctx: Some(&run_ctx),
                fallback_target: &crate::OutboxTarget::Thread { thread },
                fallback_workspace: None,
                now_ms,
            })
            .unwrap();

        let driver = Arc::new(ChannelPluginDriver::empty());
        let host = Arc::new(RecordingHost::default());
        let bound = DaemonEngine::bind_with_dir(
            daemon_dir,
            store.clone(),
            driver,
            host,
            None,
            DaemonEngineOptions::default(),
        )
        .unwrap();
        let running = bound.spawn();

        let client = DaemonIpcClient::for_agent_dir(&agent_dir);
        let (resolution, wake_receipt) = client
            .reject_with_wake(
                &pending.approval_id,
                Some("stale approval dismissed".to_owned()),
                Some("cli:owner".to_owned()),
                false,
            )
            .await
            .unwrap();

        assert_eq!(resolution.approval.status, crate::ApprovalStatus::Rejected);
        assert_eq!(
            wake_receipt, None,
            "silent reject must not enqueue an inbox wake receipt"
        );

        let status = client.status().await.unwrap();
        assert_eq!(status.pending_approvals, 0);
        assert_eq!(status.inbox.pending, 0);
        assert_eq!(status.inbox.claimed, 0);
        assert_eq!(status.inbox.completed, 0);

        client.stop().await.unwrap();
        running.stop_and_join().await.unwrap();
    }

    struct NoProgressChannelPlugin {
        progress_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[pi_plugin::channel_plugin]
    impl pi_plugin::channel::ChannelPlugin for NoProgressChannelPlugin {
        type Options = ();

        fn channel_id(&self) -> &str {
            "no-progress"
        }

        fn capabilities(&self) -> pi_plugin::channel::ChannelCapabilities {
            pi_plugin::channel::ChannelCapabilities {
                live_progress: false,
                interactive_buttons: false,
                thread_context: false,
                attachments: false,
            }
        }

        async fn deliver(
            &self,
            _item: pi_plugin::channel::OutboundDelivery,
            _signal: pi_plugin::AbortSignal,
        ) -> Result<pi_plugin::channel::OutboundReceipt, pi_plugin::channel::ChannelDeliveryError>
        {
            Ok(pi_plugin::channel::OutboundReceipt::default())
        }

        async fn update_live_progress(
            &self,
            _target: &pi_plugin::channel::LiveProgressTarget,
            _snapshot: &pi_plugin::channel::RunProgressView,
            _signal: pi_plugin::AbortSignal,
        ) -> Result<(), pi_plugin::channel::ChannelDeliveryError> {
            self.progress_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn engine_bridges_live_events_to_channel_progress_with_throttle_and_terminal_flush() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use pi_plugin::channel::RunProgressStage;

        // 0. Wire backward-compatibility check for `DaemonLiveEvent::RunStarted`.
        let legacy_run_started: DaemonLiveEvent =
            serde_json::from_str(r#"{"event":"runStarted","sessionId":"s-old","claimId":"c-old"}"#)
                .expect("legacy RunStarted without thread/replyToMessageId must deserialize");
        assert_eq!(
            legacy_run_started,
            DaemonLiveEvent::RunStarted {
                session_id: "s-old".to_owned(),
                claim_id: Some("c-old".to_owned()),
                thread: None,
                reply_to_message_id: None,
            }
        );

        let sandbox = tempfile::tempdir().expect("tempdir");
        let agent_dir = sandbox.path().join("agent");
        let host = Arc::new(RecordingHost::default());
        let host_dyn: Arc<dyn DaemonSessionHost> = host.clone();

        let webhook = Arc::new(
            LocalWebhookChannelPlugin::new(LocalWebhookOptions::loopback("progress-secret"))
                .unwrap(),
        );
        let no_progress_calls = Arc::new(AtomicUsize::new(0));
        let no_progress = Arc::new(NoProgressChannelPlugin {
            progress_calls: Arc::clone(&no_progress_calls),
        });
        let driver =
            Arc::new(ChannelPluginDriver::new(vec![webhook.clone(), no_progress]).unwrap());

        let options = DaemonEngineOptions {
            progress_throttle_interval: Duration::from_millis(40),
            ..DaemonEngineOptions::default()
        };

        let bound = DaemonEngine::bind(&agent_dir, options, move |_store| {
            Ok((Arc::clone(&driver), Arc::clone(&host_dyn), None))
        })
        .expect("bind engine");
        let running = bound.spawn();
        let client = DaemonIpcClient::for_agent_dir(&agent_dir);
        let _ = client.status().await.expect("daemon ready");

        // 1. Run 1: rapid TextDelta / ToolStart / ToolEnd burst + RunFinished -> throttled + Completed.
        let thread_1 = ThreadKey::thread("local-webhook", "chat-1", "root-1");
        host.emit(DaemonLiveEvent::RunStarted {
            session_id: "sess-prog-1".to_owned(),
            claim_id: Some("claim-1".to_owned()),
            thread: Some(thread_1.clone()),
            reply_to_message_id: Some("msg-origin-1".to_owned()),
        });
        for i in 0..15 {
            host.emit(DaemonLiveEvent::TextDelta {
                session_id: "sess-prog-1".to_owned(),
                delta: format!("chunk-{i} "),
            });
        }
        host.emit(DaemonLiveEvent::ToolStart {
            session_id: "sess-prog-1".to_owned(),
            tool_call_id: "tc-1".to_owned(),
            tool_name: "read".to_owned(),
            args_json: r#"{"path":"src/lib.rs"}"#.to_owned(),
        });
        host.emit(DaemonLiveEvent::ToolEnd {
            session_id: "sess-prog-1".to_owned(),
            tool_call_id: "tc-1".to_owned(),
            tool_name: "read".to_owned(),
            output_preview: "fn main() {}".to_owned(),
            is_error: false,
        });
        // Sleep > throttle interval so at least one throttled intermediate update flushes.
        tokio::time::sleep(Duration::from_millis(80)).await;
        host.emit(DaemonLiveEvent::TextDelta {
            session_id: "sess-prog-1".to_owned(),
            delta: "final answer.".to_owned(),
        });
        host.emit(DaemonLiveEvent::RunFinished {
            session_id: "sess-prog-1".to_owned(),
            claim_id: Some("claim-1".to_owned()),
            deferred_for_approval: false,
            error: None,
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let run1_updates = loop {
            let updates: Vec<_> = webhook
                .progress_updates()
                .into_iter()
                .filter(|(target, _)| target.run_id == "claim-1")
                .collect();
            if updates
                .last()
                .is_some_and(|(_, view)| view.stage == RunProgressStage::Completed)
            {
                break updates;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for Completed progress flush; got: {updates:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        assert!(
            run1_updates.len() >= 2 && run1_updates.len() < 10,
            "expected throttled updates (between 2 and 9 for 18+ raw events), got {}",
            run1_updates.len()
        );
        for (target, _) in &run1_updates {
            assert_eq!(target.thread, thread_1);
            assert_eq!(target.external_message_id.as_deref(), Some("msg-origin-1"));
        }
        let (_, final_view_1) = run1_updates.last().unwrap();
        assert_eq!(final_view_1.stage, RunProgressStage::Completed);
        assert!(
            final_view_1
                .assistant_preview
                .as_deref()
                .unwrap_or_default()
                .contains("final answer."),
            "final progress view should preserve accumulated preview: {final_view_1:?}"
        );
        assert!(
            !final_view_1.recent_tool_cards.is_empty(),
            "final progress view should include recent tool cards: {final_view_1:?}"
        );

        // 2. Run 2: RunFinished with error -> immediate Failed flush.
        let thread_2 = ThreadKey::new("local-webhook", "chat-2");
        host.emit(DaemonLiveEvent::RunStarted {
            session_id: "sess-prog-2".to_owned(),
            claim_id: Some("claim-2".to_owned()),
            thread: Some(thread_2.clone()),
            reply_to_message_id: Some("msg-origin-2".to_owned()),
        });
        host.emit(DaemonLiveEvent::RunFinished {
            session_id: "sess-prog-2".to_owned(),
            claim_id: Some("claim-2".to_owned()),
            deferred_for_approval: false,
            error: Some("provider returned 503".to_owned()),
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let run2_updates = loop {
            let updates: Vec<_> = webhook
                .progress_updates()
                .into_iter()
                .filter(|(target, _)| target.run_id == "claim-2")
                .collect();
            if updates
                .last()
                .is_some_and(|(_, view)| view.stage == RunProgressStage::Failed)
            {
                break updates;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for Failed progress flush; got: {updates:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(
            run2_updates
                .last()
                .unwrap()
                .0
                .external_message_id
                .as_deref(),
            Some("msg-origin-2")
        );

        // 3. Run 3: ApprovalRequested -> immediate AwaitingApproval flush (not overwritten by deferred RunFinished).
        let thread_3 = ThreadKey::new("local-webhook", "chat-3");
        host.emit(DaemonLiveEvent::RunStarted {
            session_id: "sess-prog-3".to_owned(),
            claim_id: Some("claim-3".to_owned()),
            thread: Some(thread_3.clone()),
            reply_to_message_id: Some("msg-origin-3".to_owned()),
        });
        host.emit(DaemonLiveEvent::ApprovalRequested {
            session_id: "sess-prog-3".to_owned(),
            approval: Box::new(PendingApproval {
                approval_id: "appr-prog-3".to_owned(),
                session_id: "sess-prog-3".to_owned(),
                run_id: "claim-3".to_owned(),
                tool_call_id: "tc-appr-3".to_owned(),
                tool_name: "bash".to_owned(),
                canonical_args_json: r#"{"command":"git push"}"#.to_owned(),
                canonical_args_hash: "hash-3".to_owned(),
                summary: "Run git push".to_owned(),
                thread: Some(thread_3.clone()),
                workspace: None,
                status: crate::ApprovalStatus::Pending,
                created_at_ms: 1_000,
                expires_at_ms: 100_000,
                resolved_at_ms: None,
                resolved_by: None,
                resolution_note: None,
            }),
        });
        host.emit(DaemonLiveEvent::RunFinished {
            session_id: "sess-prog-3".to_owned(),
            claim_id: Some("claim-3".to_owned()),
            deferred_for_approval: true,
            error: None,
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let updates: Vec<_> = webhook
                .progress_updates()
                .into_iter()
                .filter(|(target, _)| target.run_id == "claim-3")
                .collect();
            if updates
                .iter()
                .any(|(_, view)| view.stage == RunProgressStage::AwaitingApproval)
            {
                tokio::time::sleep(Duration::from_millis(60)).await;
                let final_updates: Vec<_> = webhook
                    .progress_updates()
                    .into_iter()
                    .filter(|(target, _)| target.run_id == "claim-3")
                    .collect();
                assert_eq!(
                    final_updates.last().unwrap().1.stage,
                    RunProgressStage::AwaitingApproval,
                    "deferred RunFinished must not overwrite AwaitingApproval with Completed: {final_updates:?}"
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for AwaitingApproval flush; got: {updates:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 4. Channel advertising `live_progress: false` must never receive `update_live_progress`.
        host.emit(DaemonLiveEvent::RunStarted {
            session_id: "sess-no-prog".to_owned(),
            claim_id: Some("claim-np".to_owned()),
            thread: Some(ThreadKey::new("no-progress", "chat-np")),
            reply_to_message_id: None,
        });
        host.emit(DaemonLiveEvent::TextDelta {
            session_id: "sess-no-prog".to_owned(),
            delta: "ignored for non-progress channel".to_owned(),
        });
        host.emit(DaemonLiveEvent::RunFinished {
            session_id: "sess-no-prog".to_owned(),
            claim_id: Some("claim-np".to_owned()),
            deferred_for_approval: false,
            error: None,
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            no_progress_calls.load(Ordering::SeqCst),
            0,
            "channel with capabilities().live_progress == false must never be called"
        );

        client.stop().await.unwrap();
        running.stop_and_join().await.unwrap();
    }

    #[tokio::test]
    async fn pairing_code_redemption_through_engine_enqueues_confirmation_outbox_delivery() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        let sandbox = tempfile::tempdir().expect("tempdir");
        let agent_dir = sandbox.path().join("agent");
        let host = Arc::new(RecordingHost::default());
        let host_dyn: Arc<dyn DaemonSessionHost> = host.clone();

        let webhook = Arc::new(
            LocalWebhookChannelPlugin::new(LocalWebhookOptions::loopback("pair-test-secret"))
                .unwrap(),
        );
        let driver = Arc::new(ChannelPluginDriver::new(vec![webhook.clone()]).unwrap());
        let options = DaemonEngineOptions {
            outbox_dispatch_interval: Duration::from_millis(20),
            ..DaemonEngineOptions::default()
        };

        let bound = DaemonEngine::bind(&agent_dir, options, move |_store| {
            Ok((Arc::clone(&driver), Arc::clone(&host_dyn), None))
        })
        .expect("bind engine");
        let running = bound.spawn();
        let client = DaemonIpcClient::for_agent_dir(&agent_dir);

        let addr = tokio::time::timeout(Duration::from_secs(2), webhook.wait_until_listening())
            .await
            .expect("webhook listening");

        let pair_report = client
            .pair(Some("local-webhook".to_owned()), false, None)
            .await
            .expect("issue 6-digit pairing code");
        let code = pair_report
            .issued_code
            .expect("6-digit pairing code must be issued");
        assert_eq!(code.len(), 6);

        // Redeem the 6-digit code through the channel's `InboxSink` via its HTTP endpoint.
        let body = serde_json::to_vec(&serde_json::json!({
            "senderId": "owner-bob",
            "text": code,
            "externalMessageId": "pair-msg-1",
            "dedupeKey": "pair-dedupe-1"
        }))
        .unwrap();
        let req = format!(
            "POST /v1/inbox/owner-dm HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer pair-test-secret\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.write_all(&body).await.unwrap();
        stream.flush().await.unwrap();
        let mut raw_resp = Vec::new();
        stream.read_to_end(&mut raw_resp).await.unwrap();
        let resp_text = String::from_utf8_lossy(&raw_resp);
        assert!(
            resp_text.starts_with("HTTP/1.1 202") || resp_text.starts_with("HTTP/1.1 200"),
            "unexpected webhook response: {resp_text}"
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let deliveries = loop {
            let list = webhook.deliveries();
            if !list.is_empty() {
                break list;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for pairing confirmation DirectReply delivery"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        };

        assert_eq!(deliveries.len(), 1);
        let receipt_msg = &deliveries[0];
        assert_eq!(
            receipt_msg.level,
            pi_plugin::channel::OutboundLevel::DirectReply
        );
        assert_eq!(
            receipt_msg.target,
            ThreadKey::new("local-webhook", "owner-dm")
        );
        assert_eq!(
            receipt_msg.reply_to_message_id.as_deref(),
            Some("pair-msg-1")
        );
        assert!(
            receipt_msg.body.contains("/stop") && receipt_msg.body.contains("/adopt"),
            "pairing confirmation must mention /stop and /adopt shortcuts, got: {}",
            receipt_msg.body
        );

        client.stop().await.unwrap();
        running.stop_and_join().await.unwrap();
    }

    struct SlowTerminalChannelPlugin {
        delay: Duration,
        in_progress_notify: Arc<tokio::sync::Notify>,
        updates: Arc<
            Mutex<
                Vec<(
                    pi_plugin::channel::LiveProgressTarget,
                    pi_plugin::channel::RunProgressView,
                    bool,
                )>,
            >,
        >,
    }

    #[pi_plugin::channel_plugin]
    impl pi_plugin::channel::ChannelPlugin for SlowTerminalChannelPlugin {
        type Options = ();

        fn channel_id(&self) -> &str {
            "slow-progress"
        }

        fn capabilities(&self) -> pi_plugin::channel::ChannelCapabilities {
            pi_plugin::channel::ChannelCapabilities {
                live_progress: true,
                interactive_buttons: false,
                thread_context: false,
                attachments: false,
            }
        }

        async fn deliver(
            &self,
            _item: pi_plugin::channel::OutboundDelivery,
            _signal: pi_plugin::AbortSignal,
        ) -> Result<pi_plugin::channel::OutboundReceipt, pi_plugin::channel::ChannelDeliveryError>
        {
            Ok(pi_plugin::channel::OutboundReceipt::default())
        }

        async fn update_live_progress(
            &self,
            target: &pi_plugin::channel::LiveProgressTarget,
            snapshot: &pi_plugin::channel::RunProgressView,
            signal: pi_plugin::AbortSignal,
        ) -> Result<(), pi_plugin::channel::ChannelDeliveryError> {
            self.in_progress_notify.notify_waiters();
            tokio::time::sleep(self.delay).await;
            let was_aborted = signal.is_aborted();
            self.updates
                .lock()
                .unwrap()
                .push((target.clone(), snapshot.clone(), was_aborted));
            if was_aborted {
                return Err(pi_plugin::channel::ChannelDeliveryError::Aborted);
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn progress_bridge_survives_burst_over_512_events_and_preserves_terminal_flushes_across_shutdown()
     {
        use pi_plugin::channel::RunProgressStage;

        let sandbox = tempfile::tempdir().expect("tempdir");
        let agent_dir = sandbox.path().join("agent");
        let host = Arc::new(RecordingHost::default());
        let host_dyn: Arc<dyn DaemonSessionHost> = host.clone();

        let in_progress_notify = Arc::new(tokio::sync::Notify::new());
        let recorded_updates = Arc::new(Mutex::new(Vec::new()));
        let slow_channel = Arc::new(SlowTerminalChannelPlugin {
            delay: Duration::from_millis(60),
            in_progress_notify: Arc::clone(&in_progress_notify),
            updates: Arc::clone(&recorded_updates),
        });
        let driver = Arc::new(ChannelPluginDriver::new(vec![slow_channel]).unwrap());

        let options = DaemonEngineOptions {
            progress_throttle_interval: Duration::from_millis(20),
            channel_drain_timeout: Duration::from_secs(2),
            ..DaemonEngineOptions::default()
        };

        let bound = DaemonEngine::bind(&agent_dir, options, move |_store| {
            Ok((Arc::clone(&driver), Arc::clone(&host_dyn), None))
        })
        .expect("bind engine");
        let running = bound.spawn();
        let client = DaemonIpcClient::for_agent_dir(&agent_dir);
        let _ = client.status().await.expect("daemon ready");

        // 1. Burst >512 events (700 TextDeltas) while slow channel is updating -> RunFinished MUST NOT be dropped.
        let burst_thread = ThreadKey::new("slow-progress", "chat-burst");
        host.emit(DaemonLiveEvent::RunStarted {
            session_id: "sess-burst".to_owned(),
            claim_id: Some("claim-burst".to_owned()),
            thread: Some(burst_thread.clone()),
            reply_to_message_id: Some("msg-burst".to_owned()),
        });
        for i in 0..700 {
            host.emit(DaemonLiveEvent::TextDelta {
                session_id: "sess-burst".to_owned(),
                delta: format!("d{i} "),
            });
        }
        host.emit(DaemonLiveEvent::RunFinished {
            session_id: "sess-burst".to_owned(),
            claim_id: Some("claim-burst".to_owned()),
            deferred_for_approval: false,
            error: None,
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let done = recorded_updates.lock().unwrap().iter().any(|(t, v, ab)| {
                t.run_id == "claim-burst" && v.stage == RunProgressStage::Completed && !ab
            });
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "burst >512 events dropped terminal Completed flush: {:?}",
                *recorded_updates.lock().unwrap()
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // 2. Displaced prior run on same session_id flushes Interrupted before replacement takes over.
        let displaced_thread = ThreadKey::new("slow-progress", "chat-displaced");
        host.emit(DaemonLiveEvent::RunStarted {
            session_id: "sess-displaced".to_owned(),
            claim_id: Some("claim-old".to_owned()),
            thread: Some(displaced_thread.clone()),
            reply_to_message_id: None,
        });
        host.emit(DaemonLiveEvent::RunStarted {
            session_id: "sess-displaced".to_owned(),
            claim_id: Some("claim-new".to_owned()),
            thread: Some(displaced_thread.clone()),
            reply_to_message_id: None,
        });
        host.emit(DaemonLiveEvent::RunFinished {
            session_id: "sess-displaced".to_owned(),
            claim_id: Some("claim-new".to_owned()),
            deferred_for_approval: false,
            error: None,
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let (old_closed, new_closed) = {
                let guard = recorded_updates.lock().unwrap();
                let old_closed = guard.iter().any(|(t, v, ab)| {
                    t.run_id == "claim-old" && v.stage == RunProgressStage::Interrupted && !ab
                });
                let new_closed = guard.iter().any(|(t, v, ab)| {
                    t.run_id == "claim-new" && v.stage == RunProgressStage::Completed && !ab
                });
                (old_closed, new_closed)
            };
            if old_closed && new_closed {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "displaced run must flush Interrupted before new run finishes: {:?}",
                *recorded_updates.lock().unwrap()
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // 3. ApprovalRequested already flushed AwaitingApproval MUST NOT be overwritten with Interrupted on shutdown.
        let appr_thread = ThreadKey::new("slow-progress", "chat-appr-shutdown");
        host.emit(DaemonLiveEvent::RunStarted {
            session_id: "sess-appr-shutdown".to_owned(),
            claim_id: Some("claim-appr-shutdown".to_owned()),
            thread: Some(appr_thread.clone()),
            reply_to_message_id: None,
        });
        host.emit(DaemonLiveEvent::ApprovalRequested {
            session_id: "sess-appr-shutdown".to_owned(),
            approval: Box::new(PendingApproval {
                approval_id: "appr-sd-1".to_owned(),
                session_id: "sess-appr-shutdown".to_owned(),
                run_id: "claim-appr-shutdown".to_owned(),
                tool_call_id: "tc-sd-1".to_owned(),
                tool_name: "bash".to_owned(),
                canonical_args_json: r#"{"command":"rm -rf build"}"#.to_owned(),
                canonical_args_hash: "hash-sd-1".to_owned(),
                summary: "Clean build dir".to_owned(),
                thread: Some(appr_thread.clone()),
                workspace: None,
                status: crate::ApprovalStatus::Pending,
                created_at_ms: 1_000,
                expires_at_ms: 100_000,
                resolved_at_ms: None,
                resolved_by: None,
                resolution_note: None,
            }),
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let flushed = recorded_updates.lock().unwrap().iter().any(|(t, v, ab)| {
                t.run_id == "claim-appr-shutdown"
                    && v.stage == RunProgressStage::AwaitingApproval
                    && !ab
            });
            if flushed {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for AwaitingApproval flush"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // 4. In-flight terminal RunFinished flush MUST NOT be aborted when daemon shuts down concurrently!
        let inflight_thread = ThreadKey::new("slow-progress", "chat-inflight-shutdown");
        let entered = in_progress_notify.notified();
        tokio::pin!(entered);
        entered.as_mut().enable();

        host.emit(DaemonLiveEvent::RunStarted {
            session_id: "sess-inflight-shutdown".to_owned(),
            claim_id: Some("claim-inflight-shutdown".to_owned()),
            thread: Some(inflight_thread),
            reply_to_message_id: Some("msg-inflight".to_owned()),
        });
        host.emit(DaemonLiveEvent::RunFinished {
            session_id: "sess-inflight-shutdown".to_owned(),
            claim_id: Some("claim-inflight-shutdown".to_owned()),
            deferred_for_approval: false,
            error: None,
        });
        // Wait until `update_live_progress` is actively sleeping mid-call, then immediately trigger shutdown.
        tokio::time::timeout(Duration::from_secs(2), entered)
            .await
            .expect("terminal flush entered update_live_progress");

        client.stop().await.unwrap();
        running.stop_and_join().await.unwrap();

        let all = recorded_updates.lock().unwrap();
        let inflight_terminal: Vec<_> = all
            .iter()
            .filter(|(t, _, _)| t.run_id == "claim-inflight-shutdown")
            .collect();
        assert!(
            inflight_terminal
                .iter()
                .any(|(_, v, aborted)| v.stage == RunProgressStage::Completed && !aborted),
            "in-flight terminal flush must finish without being cancelled on shutdown: {inflight_terminal:?}"
        );

        let appr_stages: Vec<_> = all
            .iter()
            .filter(|(t, _, _)| t.run_id == "claim-appr-shutdown")
            .map(|(_, v, _)| v.stage)
            .collect();
        assert_eq!(
            appr_stages.last().copied(),
            Some(RunProgressStage::AwaitingApproval),
            "shutdown must not overwrite already-flushed AwaitingApproval with Interrupted: {appr_stages:?}"
        );
    }

    #[tokio::test]
    async fn recovered_assistant_error_and_abort_followed_by_clean_turn_complete_as_completed() {
        use pi_core::{
            AssistantMessage, ContentBlock, Message, ModelId, ProviderId, StopReason, TextContent,
            Usage,
        };
        use pi_plugin::channel::RunProgressStage;

        let sandbox = tempfile::tempdir().expect("tempdir");
        let agent_dir = sandbox.path().join("agent");
        let host = Arc::new(RecordingHost::default());
        let host_dyn: Arc<dyn DaemonSessionHost> = host.clone();

        let recorded_updates = Arc::new(Mutex::new(Vec::new()));
        let channel = Arc::new(SlowTerminalChannelPlugin {
            delay: Duration::from_millis(5),
            in_progress_notify: Arc::new(tokio::sync::Notify::new()),
            updates: Arc::clone(&recorded_updates),
        });
        let driver = Arc::new(ChannelPluginDriver::new(vec![channel]).unwrap());

        let options = DaemonEngineOptions {
            progress_throttle_interval: Duration::from_millis(10),
            ..DaemonEngineOptions::default()
        };
        let bound = DaemonEngine::bind(&agent_dir, options, move |_store| {
            Ok((Arc::clone(&driver), Arc::clone(&host_dyn), None))
        })
        .expect("bind engine");
        let running = bound.spawn();
        let client = DaemonIpcClient::for_agent_dir(&agent_dir);
        let _ = client.status().await.expect("daemon ready");

        let make_assistant = |stop_reason: StopReason, error_message: Option<&str>, text: &str| {
            Box::new(Message::Assistant(Arc::new(AssistantMessage {
                duration_ms: None,
                thinking_level: None,
                provider_thinking_level: None,
                content: vec![ContentBlock::Text(TextContent {
                    text: text.to_owned(),
                    text_signature: None,
                })],
                api: "openai-completions".to_owned(),
                provider: ProviderId::new("test"),
                model: ModelId::new("test-model"),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: Usage::default(),
                stop_reason,
                error_message: error_message.map(str::to_owned),
                deferred: None,
                raw_stop_reason: None,
                end_turn: None,
                timestamp_ms: 1_000,
            })))
        };

        // 1. Assistant StopReason::Error recovered by a subsequent clean StopReason::Stop -> Completed.
        host.emit(DaemonLiveEvent::RunStarted {
            session_id: "sess-recover-err".to_owned(),
            claim_id: Some("claim-recover-err".to_owned()),
            thread: Some(ThreadKey::new("slow-progress", "chat-recover-err")),
            reply_to_message_id: None,
        });
        host.emit(DaemonLiveEvent::MessageAdded {
            session_id: "sess-recover-err".to_owned(),
            message: make_assistant(StopReason::Error, Some("transient 503"), ""),
        });
        host.emit(DaemonLiveEvent::MessageAdded {
            session_id: "sess-recover-err".to_owned(),
            message: make_assistant(StopReason::Stop, None, "Recovered cleanly"),
        });
        host.emit(DaemonLiveEvent::RunFinished {
            session_id: "sess-recover-err".to_owned(),
            claim_id: Some("claim-recover-err".to_owned()),
            deferred_for_approval: false,
            error: None,
        });

        // 2. Assistant StopReason::Aborted followed by a subsequent clean StopReason::Stop -> Completed.
        host.emit(DaemonLiveEvent::RunStarted {
            session_id: "sess-recover-abort".to_owned(),
            claim_id: Some("claim-recover-abort".to_owned()),
            thread: Some(ThreadKey::new("slow-progress", "chat-recover-abort")),
            reply_to_message_id: None,
        });
        host.emit(DaemonLiveEvent::MessageAdded {
            session_id: "sess-recover-abort".to_owned(),
            message: make_assistant(StopReason::Aborted, None, ""),
        });
        host.emit(DaemonLiveEvent::MessageAdded {
            session_id: "sess-recover-abort".to_owned(),
            message: make_assistant(StopReason::Stop, None, "Completed on retry"),
        });
        host.emit(DaemonLiveEvent::RunFinished {
            session_id: "sess-recover-abort".to_owned(),
            claim_id: Some("claim-recover-abort".to_owned()),
            deferred_for_approval: false,
            error: None,
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let (err_stage, abort_stage) = {
                let guard = recorded_updates.lock().unwrap();
                let err_stage = guard
                    .iter()
                    .rev()
                    .find(|(t, _, _)| t.run_id == "claim-recover-err")
                    .map(|(_, v, _)| v.stage);
                let abort_stage = guard
                    .iter()
                    .rev()
                    .find(|(t, _, _)| t.run_id == "claim-recover-abort")
                    .map(|(_, v, _)| v.stage);
                (err_stage, abort_stage)
            };
            if err_stage == Some(RunProgressStage::Completed)
                && abort_stage == Some(RunProgressStage::Completed)
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "expected both recovered runs to finish as Completed, got err={err_stage:?}, abort={abort_stage:?}"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        client.stop().await.unwrap();
        running.stop_and_join().await.unwrap();
    }

    #[tokio::test]
    async fn thinking_delta_updates_live_progress_stage_and_resets_per_thinking_block() {
        use pi_plugin::channel::{RunProgressStage, RunProgressView};

        // Wire roundtrip check for ThinkingDelta.
        let wire_event = DaemonLiveEvent::ThinkingDelta {
            session_id: "sess-think".to_owned(),
            delta: "TRAE 排队中：第 370 位".to_owned(),
        };
        let encoded = serde_json::to_string(&wire_event).unwrap();
        assert!(encoded.contains("\"event\":\"thinkingDelta\""));
        let decoded: DaemonLiveEvent = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, wire_event);

        let sandbox = tempfile::tempdir().expect("tempdir");
        let agent_dir = sandbox.path().join("agent");
        let host = Arc::new(RecordingHost::default());
        let host_dyn: Arc<dyn DaemonSessionHost> = host.clone();

        let recorded_updates = Arc::new(Mutex::new(Vec::new()));
        let channel = Arc::new(SlowTerminalChannelPlugin {
            delay: Duration::from_millis(2),
            in_progress_notify: Arc::new(tokio::sync::Notify::new()),
            updates: Arc::clone(&recorded_updates),
        });
        let driver = Arc::new(ChannelPluginDriver::new(vec![channel]).unwrap());

        let options = DaemonEngineOptions {
            progress_throttle_interval: Duration::from_millis(15),
            ..DaemonEngineOptions::default()
        };
        let bound = DaemonEngine::bind(&agent_dir, options, move |_store| {
            Ok((Arc::clone(&driver), Arc::clone(&host_dyn), None))
        })
        .expect("bind engine");
        let running = bound.spawn();
        let client = DaemonIpcClient::for_agent_dir(&agent_dir);
        let _ = client.status().await.expect("daemon ready");

        host.emit(DaemonLiveEvent::RunStarted {
            session_id: "sess-think".to_owned(),
            claim_id: Some("claim-think".to_owned()),
            thread: Some(ThreadKey::new("slow-progress", "chat-think")),
            reply_to_message_id: None,
        });
        // First thinking block (simulating queue status update #1).
        host.emit(DaemonLiveEvent::ThinkingDelta {
            session_id: "sess-think".to_owned(),
            delta: String::new(),
        });
        host.emit(DaemonLiveEvent::ThinkingDelta {
            session_id: "sess-think".to_owned(),
            delta: "TRAE 排队中：第 370 位".to_owned(),
        });
        tokio::time::sleep(Duration::from_millis(45)).await;

        // Second thinking block (empty delta resets preview so #2 replaces #1 cleanly).
        host.emit(DaemonLiveEvent::ThinkingDelta {
            session_id: "sess-think".to_owned(),
            delta: String::new(),
        });
        host.emit(DaemonLiveEvent::ThinkingDelta {
            session_id: "sess-think".to_owned(),
            delta: "TRAE 排队中：第 299 位".to_owned(),
        });
        tokio::time::sleep(Duration::from_millis(45)).await;

        host.emit(DaemonLiveEvent::TextDelta {
            session_id: "sess-think".to_owned(),
            delta: "Hi! How can I help?".to_owned(),
        });
        tokio::time::sleep(Duration::from_millis(45)).await;

        host.emit(DaemonLiveEvent::RunFinished {
            session_id: "sess-think".to_owned(),
            claim_id: Some("claim-think".to_owned()),
            deferred_for_approval: false,
            error: None,
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let done = recorded_updates.lock().unwrap().iter().any(|(t, v, _)| {
                t.run_id == "claim-think" && v.stage == RunProgressStage::Completed
            });
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for Completed"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        let updates: Vec<RunProgressView> = recorded_updates
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _, _)| t.run_id == "claim-think")
            .map(|(_, v, _)| v.clone())
            .collect();
        let thinking_headlines: Vec<String> = updates
            .iter()
            .filter(|v| v.stage == RunProgressStage::Thinking)
            .filter_map(|v| v.headline.clone())
            .collect();
        assert!(
            thinking_headlines.iter().any(|h| h.contains("第 370 位")),
            "expected first thinking block headline, got: {thinking_headlines:?}"
        );
        assert!(
            thinking_headlines
                .iter()
                .any(|h| h.contains("第 299 位") && !h.contains("第 370 位")),
            "expected second thinking block to replace first cleanly, got: {thinking_headlines:?}"
        );
        assert!(
            updates
                .iter()
                .any(|v| v.stage == RunProgressStage::StreamingResponse),
            "expected transition to StreamingResponse on TextDelta"
        );

        client.stop().await.unwrap();
        running.stop_and_join().await.unwrap();
    }
}
