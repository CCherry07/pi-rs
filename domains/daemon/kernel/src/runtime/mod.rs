//! Always-On daemon runtime coordinator, Unix IPC server/client, supervisor, and loopback webhook channel.

pub mod ipc;
mod progress_bridge;
pub mod supervisor;
#[cfg(test)]
mod tests;
pub mod webhook_channel;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use pi_plugin::channel::{
    ChannelPluginDriver, ChannelPluginFactory, ChannelRuntimeContext, ControlAction,
    InboundEnvelope, InboundKind, InboxAdmitError, InboxReceipt, InboxSink, OutboundLevel,
    ThreadKey,
};
use pi_plugin::{AbortHandle, AbortSignal, PrepareContext};
use tokio::net::UnixListener;
use tokio::sync::{Notify, broadcast, mpsc};
use tokio::task::JoinSet;

use self::ipc::server::handle_ipc_connection;
use self::ipc::{
    DaemonDreamReport, DaemonHandoffReport, DaemonLiveEvent, DaemonSessionSnapshot,
    DaemonSessionSummary, DaemonWorktreeInfo, SessionLeaseRelease,
};
use self::progress_bridge::{AbortOnDrop, run_live_progress_bridge};
use crate::{
    AdmitOutcome, ApprovalService, DaemonError, DaemonStore, DreamOutcomeStatus, DreamingState,
    DurableInbox, DurableOutbox, GlobalTimerTicker, InboxClaim, OutboxDispatcher,
    OutboxEnqueueRequest, PairingService, PrivateDaemonDir, TimerRunOutcome,
};

/// Callback invoked whenever a running session emits a live transcript/tool/approval event.
pub type LiveEventSink = Arc<dyn Fn(DaemonLiveEvent) + Send + Sync>;

/// Factory closure invoked on [`crate::IpcRequest::Reload`] to prepare candidate channel factories.
pub type ChannelFactoryReloadFn =
    Arc<dyn Fn(&PrepareContext) -> Result<Vec<ChannelPluginFactory>, String> + Send + Sync>;

/// Dynamic query closure returning the bound `local-webhook` loopback address, when active.
pub type WebhookAddrProbe = Arc<dyn Fn() -> Option<SocketAddr> + Send + Sync>;

/// Dynamic query closure returning the currently active [`crate::OwnerPermissionMode`].
pub type PermissionModeProbe = Arc<dyn Fn() -> crate::OwnerPermissionMode + Send + Sync>;

/// Dynamic query closure returning the currently active declarative [`crate::PermissionRuleCounts`].
pub type PermissionRulesProbe = Arc<dyn Fn() -> crate::PermissionRuleCounts + Send + Sync>;

/// Execution summary returned by [`DaemonSessionHost::execute_claim`].
#[derive(Debug, Clone)]
pub struct HostClaimOutcome {
    pub claim_id: String,
    pub thread: ThreadKey,
    pub session_id: String,
    pub session_jsonl_path: Option<PathBuf>,
    pub active_cwd: PathBuf,
    pub active_workspace: Option<String>,
    pub deferred_for_approval: bool,
    pub diagnostics: Vec<String>,
}

/// Domain-neutral host port connecting [`DaemonEngine`] to domain session execution
/// (such as `pi_coding::CodingDaemonSessionRunner`) without violating the inward dependency DAG.
#[async_trait]
pub trait DaemonSessionHost: Send + Sync {
    fn set_live_event_sink(&self, _sink: Option<LiveEventSink>) {}

    async fn execute_claim(&self, claim: InboxClaim) -> Result<HostClaimOutcome, DaemonError>;

    async fn evict_idle_sessions(&self) -> usize;

    fn active_in_memory_session_count(&self) -> usize;

    fn thread_for_session(&self, session_id: &str) -> Option<ThreadKey>;

    async fn list_sessions(&self, now_ms: i64) -> Result<Vec<DaemonSessionSummary>, DaemonError>;

    async fn session_snapshot(
        &self,
        target: &str,
        now_ms: i64,
    ) -> Result<DaemonSessionSnapshot, DaemonError>;

    async fn steer_or_resolve_idle_session(
        &self,
        target: &str,
        text: &str,
    ) -> Result<(String, ThreadKey, bool), DaemonError>;

    async fn interrupt_session(&self, target: &str) -> Result<(String, bool), DaemonError>;

    async fn release_session_lease(&self, target: &str)
    -> Result<SessionLeaseRelease, DaemonError>;

    async fn handoff_session(
        &self,
        thread: &ThreadKey,
        session_id_or_path: &str,
    ) -> Result<DaemonHandoffReport, DaemonError>;

    fn list_worktrees(&self) -> Result<Vec<DaemonWorktreeInfo>, DaemonError>;

    fn prune_worktrees(&self, max_idle_ms: i64) -> Result<Vec<DaemonWorktreeInfo>, DaemonError>;

    async fn reload_host(&self) -> Result<Vec<String>, DaemonError> {
        Ok(Vec::new())
    }

    async fn run_dream(
        &self,
        _force: bool,
        _now_ms: i64,
    ) -> Result<DaemonDreamReport, DaemonError> {
        Ok(DaemonDreamReport {
            status: DreamOutcomeStatus::SkippedNoActivity,
            session_id: None,
            reviewed_sessions: 0,
            pruned_checkpoints: 0,
            summary: None,
            state: DreamingState::default(),
        })
    }

    fn dreaming_state(&self) -> Result<Option<DreamingState>, DaemonError> {
        Ok(None)
    }

    fn should_run_idle_dream(
        &self,
        _now_ms: i64,
        _active_runs: usize,
        _last_ordinary_activity_ms: i64,
    ) -> Result<bool, DaemonError> {
        Ok(false)
    }

    async fn poll_idle_dream(
        &self,
        now_ms: i64,
        active_runs: usize,
        last_ordinary_activity_ms: i64,
    ) -> Result<Option<DaemonDreamReport>, DaemonError> {
        if self.should_run_idle_dream(now_ms, active_runs, last_ordinary_activity_ms)? {
            self.run_dream(false, now_ms).await.map(Some)
        } else {
            Ok(None)
        }
    }

    async fn shutdown(&self) -> Result<(), DaemonError>;
}

/// Runtime options for [`DaemonEngine`].
#[derive(Clone)]
pub struct DaemonEngineOptions {
    pub max_concurrent_runs: usize,
    pub idle_check_interval: Duration,
    pub timer_tick_interval: Duration,
    pub outbox_dispatch_interval: Duration,
    pub progress_throttle_interval: Duration,
    pub channel_drain_timeout: Duration,
    pub prepare_context: PrepareContext,
    pub channel_reload_fn: Option<ChannelFactoryReloadFn>,
    pub webhook_addr_probe: Option<WebhookAddrProbe>,
    pub permission_mode_probe: Option<PermissionModeProbe>,
    pub permission_rules_probe: Option<PermissionRulesProbe>,
    pub rule_persister: Option<crate::RulePersister>,
}

impl std::fmt::Debug for DaemonEngineOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DaemonEngineOptions")
            .field("max_concurrent_runs", &self.max_concurrent_runs)
            .field("idle_check_interval", &self.idle_check_interval)
            .field("timer_tick_interval", &self.timer_tick_interval)
            .field("outbox_dispatch_interval", &self.outbox_dispatch_interval)
            .field(
                "progress_throttle_interval",
                &self.progress_throttle_interval,
            )
            .field("channel_drain_timeout", &self.channel_drain_timeout)
            .finish_non_exhaustive()
    }
}

impl Default for DaemonEngineOptions {
    fn default() -> Self {
        Self {
            max_concurrent_runs: 4,
            idle_check_interval: Duration::from_millis(50),
            timer_tick_interval: Duration::from_secs(1),
            outbox_dispatch_interval: Duration::from_millis(250),
            progress_throttle_interval: Duration::from_millis(300),
            channel_drain_timeout: Duration::from_secs(5),
            prepare_context: PrepareContext::default(),
            channel_reload_fn: None,
            webhook_addr_probe: None,
            permission_mode_probe: None,
            permission_rules_probe: None,
            rule_persister: None,
        }
    }
}

pub(super) struct NotifyingInboxSink {
    pub(super) inbox: DurableInbox,
    pub(super) outbox: DurableOutbox,
    pub(super) host: Arc<dyn DaemonSessionHost>,
    pub(super) wake_notify: Arc<Notify>,
}

#[async_trait]
impl InboxSink for NotifyingInboxSink {
    async fn admit(&self, envelope: InboundEnvelope) -> Result<InboxReceipt, InboxAdmitError> {
        let now_ms = pi_utils::time::unix_timestamp_ms();
        let reply_to_message_id = envelope
            .external_message_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let interrupt_thread_target = matches!(
            envelope.kind,
            InboundKind::Control {
                action: ControlAction::Interrupt
            }
        )
        .then(|| {
            let trimmed_channel = envelope.thread.channel_id.trim();
            let trimmed_conversation = envelope.thread.conversation_id.trim();
            match envelope
                .thread
                .thread_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
            {
                Some(thread_id) => {
                    ThreadKey::thread(trimmed_channel, trimmed_conversation, thread_id).to_string()
                }
                None => ThreadKey::new(trimmed_channel, trimmed_conversation).to_string(),
            }
        });
        let outcome = match DurableInbox::admit(&self.inbox, envelope, now_ms) {
            Ok(outcome) => outcome,
            Err(DaemonError::InvalidInput(message)) => {
                return Err(InboxAdmitError::Rejected(message));
            }
            Err(error) => return Err(InboxAdmitError::Storage(error.to_string())),
        };
        if let Some(target) = interrupt_thread_target
            && matches!(outcome, AdmitOutcome::Queued { .. })
        {
            // Abort any active in-flight run on this thread immediately instead of waiting
            // behind the per-thread claim lock in `DurableInbox`.
            let _ = self.host.interrupt_session(&target).await;
        }
        if let AdmitOutcome::Paired {
            ref channel_id,
            ref owner_user_id,
            ref default_route,
            ..
        } = outcome
        {
            let mut req = OutboxEnqueueRequest::to_thread(
                default_route.clone(),
                OutboundLevel::DirectReply,
                format!(
                    "Owner pairing confirmed for channel `{channel_id}` (owner `{owner_user_id}`).\n\n\
                     Available shortcuts:\n\
                     - `/stop` — interrupt the active run in this thread\n\
                     - `/adopt <session_id>` — bind this thread to an existing Pi session"
                ),
            )
            .with_title("Owner Pairing Confirmed");
            if let Some(msg_id) = reply_to_message_id {
                req = req.with_reply_to_message_id(msg_id);
            }
            let _ = self.outbox.enqueue(req, now_ms);
        }
        let receipt = outcome.to_receipt();
        if !receipt.ignored && !receipt.deduplicated {
            self.wake_notify.notify_one();
        }
        Ok(receipt)
    }
}

/// Unlinks `daemon.sock` while [`PrivateDaemonDir`] still holds `daemon.lock` (guaranteed by
/// struct field declaration order).
#[derive(Debug)]
struct SocketFileCleanupGuard {
    socket_path: PathBuf,
}

impl Drop for SocketFileCleanupGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

pub(super) struct EngineSharedState {
    pub(super) started_at_ms: i64,
    pub(super) last_ordinary_activity_ms: AtomicI64,
    pub(super) socket_path: PathBuf,
    pub(super) pairing: PairingService,
    pub(super) inbox: DurableInbox,
    pub(super) outbox: DurableOutbox,
    pub(super) outbox_dispatcher: OutboxDispatcher,
    pub(super) approvals: ApprovalService,
    pub(super) channel_driver: Arc<ChannelPluginDriver>,
    pub(super) host: Arc<dyn DaemonSessionHost>,
    pub(super) timer_ticker: Option<GlobalTimerTicker>,
    pub(super) options: DaemonEngineOptions,
    pub(super) wake_notify: Arc<Notify>,
    pub(super) live_events_tx: broadcast::Sender<DaemonLiveEvent>,
    pub(super) stop_handle: AbortHandle,
    pub(super) stop_signal: AbortSignal,
}

impl EngineSharedState {
    pub(super) fn channel_runtime_context(&self) -> ChannelRuntimeContext {
        let sink: Arc<dyn InboxSink> = Arc::new(NotifyingInboxSink {
            inbox: self.inbox.clone(),
            outbox: self.outbox.clone(),
            host: Arc::clone(&self.host),
            wake_notify: Arc::clone(&self.wake_notify),
        });
        ChannelRuntimeContext::new(sink).with_env(self.options.prepare_context.env().clone())
    }
}

struct ClaimSettlementGuard {
    claim: InboxClaim,
    state: Arc<EngineSharedState>,
    settled: bool,
}

impl ClaimSettlementGuard {
    fn new(claim: InboxClaim, state: Arc<EngineSharedState>) -> Self {
        Self {
            claim,
            state,
            settled: false,
        }
    }

    fn settle_ok(&mut self, session_id: &str, now_ms: i64) -> Result<(), DaemonError> {
        let complete_res = self
            .state
            .inbox
            .complete_claim(&self.claim.claim_id, now_ms);
        if let Some(ref ticker) = self.state.timer_ticker {
            let _ = ticker.settle_claim(
                &self.claim,
                TimerRunOutcome::completed(now_ms, Some(session_id.to_owned()), String::new()),
            );
        }
        self.settled = true;
        complete_res
    }

    fn settle_err(&mut self, err: &DaemonError, now_ms: i64) -> Result<(), DaemonError> {
        if let Some(ref ticker) = self.state.timer_ticker {
            let _ = ticker.settle_claim(
                &self.claim,
                TimerRunOutcome::failed(now_ms, None, err.to_string()),
            );
        }
        if err.is_fatal_storage() {
            self.settled = true;
            return Ok(());
        }
        let res = if self.state.stop_signal.is_aborted() {
            self.state
                .inbox
                .release_claim_for_recovery(&self.claim.claim_id, now_ms)
                .map(|_| ())
        } else {
            self.state
                .inbox
                .complete_claim(&self.claim.claim_id, now_ms)
        };
        self.settled = true;
        res
    }
}

impl Drop for ClaimSettlementGuard {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let now_ms = pi_utils::time::unix_timestamp_ms();
        if let Some(ref ticker) = self.state.timer_ticker {
            let _ = ticker.settle_claim(
                &self.claim,
                TimerRunOutcome::failed(now_ms, None, "claim execution panicked or aborted"),
            );
        }
        if self.state.stop_signal.is_aborted() {
            let _ = self
                .state
                .inbox
                .release_claim_for_recovery(&self.claim.claim_id, now_ms);
        } else {
            let _ = self
                .state
                .inbox
                .complete_claim(&self.claim.claim_id, now_ms);
        }
        self.state.wake_notify.notify_one();
    }
}

/// Handle to a spawned background [`DaemonEngine`] task.
pub struct SpawnedDaemonEngine {
    stop_handle: AbortHandle,
    join_handle: tokio::task::JoinHandle<Result<(), DaemonError>>,
}

impl SpawnedDaemonEngine {
    pub fn request_stop(&self) {
        self.stop_handle.abort();
    }

    pub async fn stop_and_join(self) -> Result<(), DaemonError> {
        self.stop_handle.abort();
        self.join_handle
            .await
            .map_err(|err| DaemonError::TransientStorage(format!("daemon task panicked: {err}")))?
    }
}

/// Exclusive lock-holding, `daemon.sock`-bound [`DaemonEngine`] ready to serve.
pub struct BoundDaemonEngine {
    listener: UnixListener,
    recovered_claims: usize,
    state: Arc<EngineSharedState>,
    // Field drop order is significant: `socket_cleanup` unlinks `daemon.sock` BEFORE `daemon_dir`
    // releases the exclusive OS `fs2` lock on `daemon.lock`.
    socket_cleanup: SocketFileCleanupGuard,
    daemon_dir: PrivateDaemonDir,
}

impl std::fmt::Debug for BoundDaemonEngine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BoundDaemonEngine")
            .field("socket_path", &self.state.socket_path)
            .field("recovered_claims", &self.recovered_claims)
            .field("agent_dir", &self.daemon_dir.agent_dir())
            .finish_non_exhaustive()
    }
}

impl BoundDaemonEngine {
    pub fn socket_path(&self) -> &Path {
        &self.state.socket_path
    }

    pub fn recovered_claims(&self) -> usize {
        self.recovered_claims
    }

    pub fn stop_handle(&self) -> AbortHandle {
        self.state.stop_handle.clone()
    }

    pub fn spawn(self) -> SpawnedDaemonEngine {
        let stop_handle = self.state.stop_handle.clone();
        SpawnedDaemonEngine {
            stop_handle,
            join_handle: tokio::spawn(async move { self.run().await }),
        }
    }

    pub async fn run(self) -> Result<(), DaemonError> {
        let Self {
            listener,
            recovered_claims,
            state,
            socket_cleanup,
            daemon_dir,
        } = self;

        // Tap a lossless unbounded channel BEFORE wiring the host sink so initial `RunStarted`
        // and terminal `ApprovalRequested` / `RunFinished` frames can never be dropped by
        // broadcast lag while the progress bridge awaits external channel HTTP requests.
        let (progress_tx, progress_rx) = mpsc::unbounded_channel::<DaemonLiveEvent>();
        let (bridge_stop_handle, bridge_stop_signal) = AbortHandle::new();
        let _bridge_stop_guard = AbortOnDrop(bridge_stop_handle.clone());
        let progress_bridge_task = tokio::spawn(run_live_progress_bridge(
            Arc::clone(&state),
            progress_rx,
            bridge_stop_signal,
        ));

        // Wire live session events from the host into both the lossless progress bridge and
        // our broadcast hub for `SubscribeSession`.
        let tx_for_host = state.live_events_tx.clone();
        state.host.set_live_event_sink(Some(Arc::new(move |event| {
            let _ = progress_tx.send(event.clone());
            let _ = tx_for_host.send(event);
        })));

        // Start inbound `ChannelPlugin` listeners (`local-webhook`, native `cdylib` channels, etc.).
        state
            .channel_driver
            .start_all(state.channel_runtime_context())
            .await;

        if recovered_claims > 0 {
            state.wake_notify.notify_one();
        }

        // Spawn concurrent NDJSON IPC accept loop over `daemon.sock`.
        let ipc_state = Arc::clone(&state);
        let ipc_accept_task = tokio::spawn(async move {
            let mut client_tasks = JoinSet::new();
            loop {
                tokio::select! {
                    () = ipc_state.stop_signal.wait() => {
                        break;
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _addr)) => {
                                let conn_state = Arc::clone(&ipc_state);
                                client_tasks.spawn(async move {
                                    let _ = handle_ipc_connection(stream, conn_state).await;
                                });
                            }
                            Err(_) if ipc_state.stop_signal.is_aborted() => break,
                            Err(_) => {
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                        }
                    }
                    Some(_) = client_tasks.join_next(), if !client_tasks.is_empty() => {}
                }
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                while client_tasks.join_next().await.is_some() {}
            })
            .await;
        });

        // Main Sleep-Run scheduler loop: bounded concurrency (`max_concurrent_runs`),
        // `GlobalTimerTicker`, reactive + periodic `OutboxDispatcher`, `idle_ttl` eviction,
        // and 0-token idle Dreaming checks.
        let max_concurrent = state.options.max_concurrent_runs.max(1);
        let mut active_runs: JoinSet<Result<(), DaemonError>> = JoinSet::new();
        let mut active_dream: Option<tokio::task::JoinHandle<()>> = None;
        let mut idle_interval = tokio::time::interval(
            state
                .options
                .idle_check_interval
                .max(Duration::from_millis(10)),
        );
        idle_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut timer_interval = tokio::time::interval(
            state
                .options
                .timer_tick_interval
                .max(Duration::from_millis(25)),
        );
        timer_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut outbox_interval = tokio::time::interval(
            state
                .options
                .outbox_dispatch_interval
                .max(Duration::from_millis(25)),
        );
        outbox_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut loop_error: Option<DaemonError> = None;

        loop {
            if state.stop_signal.is_aborted() {
                break;
            }

            let now_ms = pi_utils::time::unix_timestamp_ms();
            if let Some(ref ticker) = state.timer_ticker {
                match ticker.tick_once(now_ms) {
                    Ok(_) => {}
                    Err(err) if err.is_fatal_storage() => {
                        loop_error = Some(err);
                        break;
                    }
                    Err(_) => {}
                }
            }

            while active_runs.len() < max_concurrent && !state.stop_signal.is_aborted() {
                let claim_now = pi_utils::time::unix_timestamp_ms();
                match state.inbox.claim_next_ready(claim_now, max_concurrent) {
                    Ok(Some(claim)) => {
                        let is_ordinary = !crate::is_dream_thread(&claim.thread);
                        if is_ordinary {
                            update_max_timestamp(&state.last_ordinary_activity_ms, claim_now);
                        }
                        let run_state = Arc::clone(&state);
                        active_runs.spawn(async move {
                            let mut settle_guard =
                                ClaimSettlementGuard::new(claim.clone(), Arc::clone(&run_state));
                            let res = run_state.host.execute_claim(claim).await;
                            let finish_now = pi_utils::time::unix_timestamp_ms();
                            if is_ordinary {
                                update_max_timestamp(
                                    &run_state.last_ordinary_activity_ms,
                                    finish_now,
                                );
                            }
                            let settle_res = match &res {
                                Ok(outcome) => {
                                    settle_guard.settle_ok(&outcome.session_id, finish_now)
                                }
                                Err(err) => settle_guard.settle_err(err, finish_now),
                            };
                            let _ = run_state
                                .outbox_dispatcher
                                .dispatch_due(&run_state.channel_driver, finish_now)
                                .await;
                            run_state.wake_notify.notify_one();
                            if let Err(settle_err) = settle_res
                                && settle_err.is_fatal_storage()
                            {
                                return Err(settle_err);
                            }
                            match res {
                                Ok(_) => Ok(()),
                                Err(err) if err.is_fatal_storage() => Err(err),
                                Err(_) => Ok(()),
                            }
                        });
                    }
                    Ok(None) => break,
                    Err(err) if err.is_fatal_storage() => {
                        loop_error = Some(err);
                        break;
                    }
                    Err(_) => break,
                }
            }
            if loop_error.is_some() {
                break;
            }

            let dispatch_now = pi_utils::time::unix_timestamp_ms();
            if let Err(err) = state
                .outbox_dispatcher
                .dispatch_due(&state.channel_driver, dispatch_now)
                .await
                && err.is_fatal_storage()
            {
                loop_error = Some(err);
                break;
            }

            let _ = state.host.evict_idle_sessions().await;

            if active_dream
                .as_ref()
                .is_some_and(tokio::task::JoinHandle::is_finished)
                && let Some(handle) = active_dream.take()
            {
                let _ = handle.await;
            }
            if active_runs.is_empty() && active_dream.is_none() && !state.stop_signal.is_aborted() {
                let dream_now_ms = pi_utils::time::unix_timestamp_ms();
                let last_activity_ms = state.last_ordinary_activity_ms.load(Ordering::Acquire);
                if state
                    .host
                    .should_run_idle_dream(dream_now_ms, 0, last_activity_ms)
                    .unwrap_or(false)
                {
                    let dream_state = Arc::clone(&state);
                    active_dream = Some(tokio::spawn(async move {
                        let recheck_now_ms = pi_utils::time::unix_timestamp_ms();
                        let recheck_activity_ms = dream_state
                            .last_ordinary_activity_ms
                            .load(Ordering::Acquire);
                        let _ = dream_state
                            .host
                            .poll_idle_dream(recheck_now_ms, 0, recheck_activity_ms)
                            .await;
                        dream_state.wake_notify.notify_one();
                    }));
                }
            }

            tokio::select! {
                () = state.stop_signal.wait() => break,
                () = state.wake_notify.notified() => {}
                Some(joined) = active_runs.join_next(), if !active_runs.is_empty() => {
                    if let Ok(Err(err)) = joined
                        && err.is_fatal_storage()
                    {
                        loop_error = Some(err);
                        break;
                    }
                }
                _ = async {
                    match active_dream.as_mut() {
                        Some(handle) => {
                            let _ = handle.await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                }, if active_dream.is_some() => {
                    active_dream = None;
                }
                _ = idle_interval.tick() => {}
                _ = timer_interval.tick() => {}
                _ = outbox_interval.tick() => {}
            }
        }

        // Graceful shutdown sequence:
        // 1. Signal stop and drain inbound channel connections.
        state.stop_handle.abort();
        state
            .channel_driver
            .shutdown(state.options.channel_drain_timeout)
            .await;

        // 2. Drain in-flight runs (and any active Dreaming pass) up to `channel_drain_timeout` and perform a final Outbox flush.
        let _ = tokio::time::timeout(state.options.channel_drain_timeout, async {
            while active_runs.join_next().await.is_some() {}
        })
        .await;
        active_runs.abort_all();
        if let Some(handle) = active_dream.take() {
            let abort_handle = handle.abort_handle();
            if tokio::time::timeout(state.options.channel_drain_timeout, handle)
                .await
                .is_err()
            {
                abort_handle.abort();
            }
        }

        let _ = state
            .outbox_dispatcher
            .dispatch_due(&state.channel_driver, pi_utils::time::unix_timestamp_ms())
            .await;

        // 3. Tear down live host sessions and wait for IPC accept loop and progress bridge to finish.
        state.host.set_live_event_sink(None);
        bridge_stop_handle.abort();
        let host_shutdown_res = state.host.shutdown().await;
        let _ = ipc_accept_task.await;
        let _ = progress_bridge_task.await;

        // 4. Unlink `daemon.sock` BEFORE releasing `daemon.lock`.
        drop(socket_cleanup);
        drop(daemon_dir);

        if let Some(err) = loop_error {
            return Err(err);
        }
        host_shutdown_res
    }
}

/// Single-owner Always-On daemon coordinator (`daemon.lock`, `state.db`, `daemon.sock`,
/// `ChannelPluginDriver`, `DurableInbox`, `GlobalTimerTicker`, `OutboxDispatcher`, and `DaemonSessionHost`).
pub struct DaemonEngine;

impl DaemonEngine {
    /// Acquires `<agent_dir>/daemon/daemon.lock` FIRST via [`PrivateDaemonDir::open`], opens
    /// `state.db`, reclaims any stale `daemon.sock` file left behind by an abnormal `SIGKILL`,
    /// binds `daemon.sock` with `0600` permissions, and recovers orphaned `Running` Inbox claims.
    pub fn bind<B>(
        agent_dir: &Path,
        options: DaemonEngineOptions,
        build: B,
    ) -> Result<BoundDaemonEngine, DaemonError>
    where
        B: FnOnce(
            &DaemonStore,
        ) -> Result<
            (
                Arc<ChannelPluginDriver>,
                Arc<dyn DaemonSessionHost>,
                Option<GlobalTimerTicker>,
            ),
            DaemonError,
        >,
    {
        let daemon_dir = PrivateDaemonDir::open(agent_dir)?;
        let store = DaemonStore::open(&daemon_dir)?;
        let (channel_driver, host, timer_ticker) = build(&store)?;
        Self::bind_with_dir(
            daemon_dir,
            store,
            channel_driver,
            host,
            timer_ticker,
            options,
        )
    }

    /// Binds `daemon.sock` and recovers orphaned claims using an already-locked [`PrivateDaemonDir`].
    pub fn bind_with_dir(
        daemon_dir: PrivateDaemonDir,
        store: DaemonStore,
        channel_driver: Arc<ChannelPluginDriver>,
        host: Arc<dyn DaemonSessionHost>,
        timer_ticker: Option<GlobalTimerTicker>,
        options: DaemonEngineOptions,
    ) -> Result<BoundDaemonEngine, DaemonError> {
        let sock_path = daemon_dir.reclaim_stale_socket()?;
        let listener = UnixListener::bind(&sock_path)?;
        let socket_cleanup = SocketFileCleanupGuard {
            socket_path: sock_path.clone(),
        };
        daemon_dir.enforce_socket_permissions()?;

        let now_ms = pi_utils::time::unix_timestamp_ms();
        let pairing = PairingService::new(store.clone());
        let inbox = DurableInbox::new(store.clone(), pairing.clone());
        let outbox = DurableOutbox::new(store.clone(), pairing.clone());
        let outbox_dispatcher = OutboxDispatcher::new(outbox.clone());
        let mut approvals = ApprovalService::new(store, outbox.clone());
        if let Some(ref persister) = options.rule_persister {
            approvals = approvals.with_rule_persister(Arc::clone(persister));
        }

        let recovered_claims = inbox.recover_orphaned_claims(now_ms)?;

        let (stop_handle, stop_signal) = AbortHandle::new();
        let (live_events_tx, _) = broadcast::channel(512);
        let state = Arc::new(EngineSharedState {
            started_at_ms: now_ms,
            last_ordinary_activity_ms: AtomicI64::new(now_ms),
            socket_path: sock_path,
            pairing,
            inbox,
            outbox,
            outbox_dispatcher,
            approvals,
            channel_driver,
            host,
            timer_ticker,
            options,
            wake_notify: Arc::new(Notify::new()),
            live_events_tx,
            stop_handle,
            stop_signal,
        });

        Ok(BoundDaemonEngine {
            listener,
            recovered_claims,
            state,
            socket_cleanup,
            daemon_dir,
        })
    }
}

fn update_max_timestamp(target: &AtomicI64, candidate_ms: i64) {
    let mut prev = target.load(Ordering::Acquire);
    while candidate_ms > prev {
        match target.compare_exchange_weak(prev, candidate_ms, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => break,
            Err(actual) => prev = actual,
        }
    }
}
