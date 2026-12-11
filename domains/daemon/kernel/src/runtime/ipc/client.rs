use std::path::{Path, PathBuf};

use pi_plugin::channel::ThreadKey;
use tokio::io::BufReader;
use tokio::net::UnixStream;

use super::protocol::{
    DaemonDreamReport, DaemonHandoffReport, DaemonLiveEvent, DaemonPairReport, DaemonReloadReport,
    DaemonSessionSnapshot, DaemonSessionSummary, DaemonStatusReport, DaemonSteerReport,
    DaemonWorktreeInfo, IpcRequest, IpcResponse, SessionLeaseRelease, map_ipc_error,
    read_ndjson_frame, write_ndjson_frame,
};
use crate::{ApprovalResolution, DaemonError};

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
    ) -> Result<DaemonPairReport, DaemonError> {
        match self.request(&IpcRequest::Pair { channel_id, list }).await? {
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

    pub async fn trigger_dream(&self, force: bool) -> Result<DaemonDreamReport, DaemonError> {
        match self.request(&IpcRequest::TriggerDream { force }).await? {
            IpcResponse::DreamReport(report) => Ok(report),
            other => Err(DaemonError::InvalidInput(format!(
                "unexpected IPC response for TriggerDream: {other:?}"
            ))),
        }
    }
}
