use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use pi_core::{ContentBlock, Message, StopReason, StreamEvent};
use pi_plugin::channel::{
    ApprovalAction, ChannelPluginDriver, ChannelPluginFactory, ChannelPrincipal,
    ChannelRuntimeContext, ControlAction, InboundEnvelope, InboundKind, InboxAdmitError,
    InboxReceipt, InboxSink, LiveProgressTarget, OutboundLevel, ReplyPolicy, RunProgressStage,
    RunProgressView, ThreadKey,
};
use pi_plugin::{
    AbortHandle, AbortSignal, FrameStyle, PrepareContext, Presentation, SemanticColor, StatusIcon,
    ViewBlock, ViewLine, ViewSpan, ViewStyle,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, broadcast, mpsc};
use tokio::task::JoinSet;

use crate::ipc::{
    DaemonHandoffReport, DaemonLiveEvent, DaemonPairReport, DaemonReloadReport,
    DaemonSessionSnapshot, DaemonSessionSummary, DaemonStatusReport, DaemonSteerReport,
    DaemonWorktreeInfo, IpcRequest, IpcResponse, SessionLeaseRelease, read_ndjson_frame,
    write_ndjson_frame,
};
use crate::{
    AdmitOutcome, ApprovalService, DaemonError, DaemonStore, DurableInbox, DurableOutbox,
    GlobalTimerTicker, InboxClaim, OutboxDispatcher, OutboxEnqueueRequest, PAIRING_CODE_TTL_MS,
    PairingService, PrivateDaemonDir, TimerRunOutcome,
};

/// Callback invoked whenever a running session emits a live transcript/tool/approval event.
pub type LiveEventSink = Arc<dyn Fn(DaemonLiveEvent) + Send + Sync>;

/// Factory closure invoked on [`IpcRequest::Reload`] to prepare candidate channel factories.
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

struct NotifyingInboxSink {
    inbox: DurableInbox,
    outbox: DurableOutbox,
    host: Arc<dyn DaemonSessionHost>,
    wake_notify: Arc<Notify>,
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

struct EngineSharedState {
    started_at_ms: i64,
    socket_path: PathBuf,
    pairing: PairingService,
    inbox: DurableInbox,
    outbox: DurableOutbox,
    outbox_dispatcher: OutboxDispatcher,
    approvals: ApprovalService,
    channel_driver: Arc<ChannelPluginDriver>,
    host: Arc<dyn DaemonSessionHost>,
    timer_ticker: Option<GlobalTimerTicker>,
    options: DaemonEngineOptions,
    wake_notify: Arc<Notify>,
    live_events_tx: broadcast::Sender<DaemonLiveEvent>,
    stop_handle: AbortHandle,
    stop_signal: AbortSignal,
}

impl EngineSharedState {
    fn channel_runtime_context(&self) -> ChannelRuntimeContext {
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
        // `GlobalTimerTicker`, reactive + periodic `OutboxDispatcher`, and `idle_ttl` eviction.
        let max_concurrent = state.options.max_concurrent_runs.max(1);
        let mut active_runs: JoinSet<Result<(), DaemonError>> = JoinSet::new();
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
                        let run_state = Arc::clone(&state);
                        active_runs.spawn(async move {
                            let mut settle_guard =
                                ClaimSettlementGuard::new(claim.clone(), Arc::clone(&run_state));
                            let res = run_state.host.execute_claim(claim).await;
                            let finish_now = pi_utils::time::unix_timestamp_ms();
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

        // 2. Drain in-flight runs up to `channel_drain_timeout` and perform a final Outbox flush.
        let _ = tokio::time::timeout(state.options.channel_drain_timeout, async {
            while active_runs.join_next().await.is_some() {}
        })
        .await;
        active_runs.abort_all();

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

fn daemon_error_to_ipc(err: DaemonError) -> IpcResponse {
    let code = match &err {
        DaemonError::AlreadyRunning { .. } => "already_running",
        DaemonError::InsecurePath(_) => "insecure_path",
        DaemonError::FatalStorage(_) => "fatal_storage",
        DaemonError::TransientStorage(_) => "transient_storage",
        DaemonError::InvalidInput(_) => "invalid_input",
        DaemonError::Io(_) => "io_error",
    };
    IpcResponse::Error {
        code: code.to_owned(),
        message: err.to_string(),
    }
}

async fn handle_ipc_connection(
    stream: UnixStream,
    state: Arc<EngineSharedState>,
) -> Result<(), DaemonError> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    loop {
        let maybe_request = tokio::select! {
            () = state.stop_signal.wait() => return Ok(()),
            read_res = read_ndjson_frame::<_, IpcRequest>(&mut reader) => read_res?,
        };
        let Some(request) = maybe_request else {
            break;
        };
        if let IpcRequest::SubscribeSession { target } = request {
            let mut live_rx = state.live_events_tx.subscribe();
            let now_ms = pi_utils::time::unix_timestamp_ms();
            match state.host.session_snapshot(&target, now_ms).await {
                Ok(snapshot) => {
                    let subscribed_id = snapshot.session_id.clone();
                    write_ndjson_frame(
                        &mut write_half,
                        &IpcResponse::Snapshot {
                            snapshot: Box::new(snapshot),
                        },
                    )
                    .await?;

                    loop {
                        tokio::select! {
                            () = state.stop_signal.wait() => break,
                            buf = reader.fill_buf() => {
                                match buf {
                                    Ok([]) | Err(_) => break,
                                    Ok(bytes) => {
                                        let len = bytes.len();
                                        reader.consume(len);
                                    }
                                }
                            }
                            recv = live_rx.recv() => {
                                match recv {
                                    Ok(event) if event.session_id() == subscribed_id => {
                                        if write_ndjson_frame(
                                            &mut write_half,
                                            &IpcResponse::LiveEvent {
                                                event: Box::new(event),
                                            },
                                        )
                                        .await
                                        .is_err()
                                        {
                                            break;
                                        }
                                    }
                                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                                    Err(broadcast::error::RecvError::Closed) => break,
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    write_ndjson_frame(&mut write_half, &daemon_error_to_ipc(err)).await?;
                }
            }
            return Ok(());
        }

        let is_stop = matches!(request, IpcRequest::Stop);
        let response = match dispatch_ipc_request(request, &state).await {
            Ok(resp) => resp,
            Err(err) => daemon_error_to_ipc(err),
        };
        write_ndjson_frame(&mut write_half, &response).await?;
        if is_stop {
            state.stop_handle.abort();
            state.wake_notify.notify_waiters();
            return Ok(());
        }
    }

    Ok(())
}

async fn dispatch_ipc_request(
    request: IpcRequest,
    state: &Arc<EngineSharedState>,
) -> Result<IpcResponse, DaemonError> {
    let now_ms = pi_utils::time::unix_timestamp_ms();

    match request {
        IpcRequest::Status => {
            let _ = state.host.evict_idle_sessions().await;
            let uptime_ms = u64::try_from(now_ms.saturating_sub(state.started_at_ms)).unwrap_or(0);
            let pending_list = state.approvals.list_pending_approvals(None, now_ms)?;
            let pending_approval_ids: Vec<String> = pending_list
                .iter()
                .map(|item| item.approval_id.clone())
                .collect();
            let webhook_listen_addr = state
                .options
                .webhook_addr_probe
                .as_ref()
                .and_then(|probe| probe());

            let status = DaemonStatusReport {
                pid: std::process::id(),
                started_at_ms: state.started_at_ms,
                uptime_ms,
                socket_path: state.socket_path.clone(),
                webhook_listen_addr,
                channel_generation: state.channel_driver.generation(),
                active_channels: state.channel_driver.channel_ids(),
                channel_diagnostics: state.channel_driver.diagnostics(),
                inbox: state.inbox.queue_counts()?,
                pending_approvals: pending_list.len(),
                pending_approval_ids,
                active_in_memory_sessions: state.host.active_in_memory_session_count(),
                outbox: state.outbox.status_counts()?,
                default_owner_route: state.pairing.default_owner_route()?,
                permission_mode: state
                    .options
                    .permission_mode_probe
                    .as_ref()
                    .map(|probe| probe()),
                permission_rules: state
                    .options
                    .permission_rules_probe
                    .as_ref()
                    .map(|probe| probe()),
            };
            Ok(IpcResponse::Status {
                status: Box::new(status),
            })
        }
        IpcRequest::Reload => {
            let mut diagnostics = Vec::new();
            let channel_generation = if let Some(ref reload_fn) = state.options.channel_reload_fn {
                let factories =
                    reload_fn(&state.options.prepare_context).map_err(DaemonError::InvalidInput)?;
                state
                    .channel_driver
                    .swap_generation(
                        &state.options.prepare_context,
                        factories,
                        state.channel_runtime_context(),
                        state.options.channel_drain_timeout,
                    )
                    .await
                    .map_err(|err| DaemonError::InvalidInput(err.to_string()))?
            } else {
                state.channel_driver.generation()
            };
            diagnostics.extend(state.host.reload_host().await?);
            diagnostics.extend(
                state
                    .channel_driver
                    .diagnostics()
                    .into_iter()
                    .filter(|d| d.generation == channel_generation)
                    .map(|d| format!("[{}] {}", d.channel_id, d.message)),
            );
            Ok(IpcResponse::Reloaded {
                report: DaemonReloadReport {
                    channel_generation,
                    active_channels: state.channel_driver.channel_ids(),
                    diagnostics,
                },
            })
        }
        IpcRequest::Stop => Ok(IpcResponse::Stopping),
        IpcRequest::Pair {
            channel_id,
            list,
            oncall_group,
        } => {
            let mut issued_code = None;
            let mut expires_at_ms = None;
            let mut target_channel = channel_id
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());

            if let Some(spec) = oncall_group {
                state.pairing.allow_oncall_group(
                    &spec.channel_id,
                    &spec.conversation_id,
                    &spec.workspace,
                )?;
                target_channel = Some(spec.channel_id);
            } else if !list {
                let ch = target_channel.as_deref().ok_or_else(|| {
                    DaemonError::InvalidInput(
                        "channel_id is required to issue a 6-digit pairing code (or pass --list)"
                            .to_owned(),
                    )
                })?;
                let code = state.pairing.issue_code(ch, now_ms)?;
                issued_code = Some(code);
                expires_at_ms = Some(now_ms.saturating_add(PAIRING_CODE_TTL_MS));
            }

            let report = DaemonPairReport {
                channel_id: target_channel,
                issued_code,
                expires_at_ms,
                default_owner_route: state.pairing.default_owner_route()?,
                owner_pairings: state.pairing.list_owner_pairings()?,
                oncall_groups: state.pairing.list_oncall_groups()?,
            };
            Ok(IpcResponse::Paired {
                report: Box::new(report),
            })
        }
        IpcRequest::Approve {
            approval_id,
            actor_id,
            session_wide,
        } => resolve_and_wake_approval(
            state,
            &approval_id,
            if session_wide {
                ApprovalAction::ApproveForSession
            } else {
                ApprovalAction::Approve
            },
            actor_id,
            now_ms,
        ),
        IpcRequest::Reject {
            approval_id,
            reason,
            actor_id,
            wake,
        } => {
            if wake {
                resolve_and_wake_approval(
                    state,
                    &approval_id,
                    ApprovalAction::Reject { reason },
                    actor_id,
                    now_ms,
                )
            } else {
                resolve_approval_silently(
                    state,
                    &approval_id,
                    ApprovalAction::Reject { reason },
                    actor_id,
                    now_ms,
                )
            }
        }
        IpcRequest::Revise {
            approval_id,
            instruction,
            actor_id,
        } => resolve_and_wake_approval(
            state,
            &approval_id,
            ApprovalAction::Revise { instruction },
            actor_id,
            now_ms,
        ),
        IpcRequest::Handoff {
            session_id_or_path,
            thread,
        } => {
            let report = state
                .host
                .handoff_session(&thread, &session_id_or_path)
                .await?;
            Ok(IpcResponse::HandedOff { report })
        }
        IpcRequest::WorktreeList => {
            let worktrees = state.host.list_worktrees()?;
            Ok(IpcResponse::Worktrees { worktrees })
        }
        IpcRequest::WorktreePrune { max_idle_ms } => {
            let pruned = state.host.prune_worktrees(max_idle_ms)?;
            Ok(IpcResponse::WorktreesPruned { pruned })
        }
        IpcRequest::ListSessions => {
            let sessions = state.host.list_sessions(now_ms).await?;
            Ok(IpcResponse::Sessions { sessions })
        }
        IpcRequest::SubscribeSession { .. } => Err(DaemonError::InvalidInput(
            "SubscribeSession is handled by the streaming connection loop".to_owned(),
        )),
        IpcRequest::SteerSession { target, text } => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err(DaemonError::InvalidInput(
                    "steer text must not be empty".to_owned(),
                ));
            }
            let (session_id, thread, steered_live) = state
                .host
                .steer_or_resolve_idle_session(&target, trimmed)
                .await?;
            let queued_inbox_receipt_id = if steered_live {
                None
            } else {
                let envelope = InboundEnvelope::new(
                    thread.clone(),
                    ChannelPrincipal::new("cli:owner").with_verified_owner(true),
                    InboundKind::Prompt {
                        text: trimmed.to_owned(),
                        attachments: Vec::new(),
                        workspace_hint: None,
                        reply_policy: ReplyPolicy::Conversational,
                    },
                );
                let outcome = state.inbox.admit_trusted(envelope, now_ms)?;
                state.wake_notify.notify_one();
                outcome.receipt_id().map(str::to_owned)
            };
            Ok(IpcResponse::SessionSteered {
                report: DaemonSteerReport {
                    session_id,
                    thread,
                    steered_live_run: steered_live,
                    queued_inbox_receipt_id,
                },
            })
        }
        IpcRequest::InterruptSession { target } => {
            let (session_id, was_running) = state.host.interrupt_session(&target).await?;
            Ok(IpcResponse::SessionInterrupted {
                session_id,
                was_running,
            })
        }
        IpcRequest::ReleaseSessionLease { target } => {
            let release = state.host.release_session_lease(&target).await?;
            Ok(IpcResponse::LeaseReleased { release })
        }
    }
}

fn resolve_and_wake_approval(
    state: &Arc<EngineSharedState>,
    approval_id: &str,
    action: ApprovalAction,
    actor_id: Option<String>,
    now_ms: i64,
) -> Result<IpcResponse, DaemonError> {
    let actor = actor_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "cli:owner".to_owned());

    let (resolution, wake_receipt_id) = state.approvals.resolve_and_enqueue_ipc_wake(
        approval_id,
        action,
        &actor,
        |resolved_approval| {
            state
                .host
                .thread_for_session(&resolved_approval.session_id)
                .or_else(|| resolved_approval.thread.clone())
                .unwrap_or_else(|| {
                    ThreadKey::new("ipc", format!("session:{}", resolved_approval.session_id))
                })
        },
        now_ms,
    )?;

    let _ = state
        .live_events_tx
        .send(DaemonLiveEvent::ApprovalResolved {
            session_id: resolution.approval.session_id.clone(),
            approval: Box::new(resolution.approval.clone()),
        });
    state.wake_notify.notify_one();

    Ok(IpcResponse::ApprovalResolved {
        resolution: Box::new(resolution),
        wake_receipt_id,
    })
}

fn resolve_approval_silently(
    state: &Arc<EngineSharedState>,
    approval_id: &str,
    action: ApprovalAction,
    actor_id: Option<String>,
    now_ms: i64,
) -> Result<IpcResponse, DaemonError> {
    let actor = actor_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "cli:owner".to_owned());

    let resolution = state
        .approvals
        .resolve_approval(approval_id, action, &actor, now_ms)?;

    let _ = state
        .live_events_tx
        .send(DaemonLiveEvent::ApprovalResolved {
            session_id: resolution.approval.session_id.clone(),
            approval: Box::new(resolution.approval.clone()),
        });

    Ok(IpcResponse::ApprovalResolved {
        resolution: Box::new(resolution),
        wake_receipt_id: None,
    })
}

const MAX_ASSISTANT_PREVIEW_CHARS: usize = 16_000;
const MAX_RECENT_TOOL_CARDS: usize = 6;
const MAX_THINKING_PREVIEW_CHARS: usize = 400;
const PROGRESS_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(3);
const MAX_PROGRESS_CALL_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_PROGRESS_CALL_TIMEOUT: Duration = Duration::from_millis(100);

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct TrackedToolCard {
    tool_call_id: String,
    args_snippet: String,
    card: Presentation,
    running: bool,
}

struct TrackedRunProgress {
    target: LiveProgressTarget,
    started_at: Instant,
    last_flushed_at: Instant,
    stage: RunProgressStage,
    headline: Option<String>,
    thinking_preview: String,
    assistant_preview: String,
    recent_tools: VecDeque<TrackedToolCard>,
    latest_stream_event: Option<StreamEvent>,
    total_tokens: u64,
    interrupt_action_id: Option<String>,
    interrupted: bool,
    last_assistant_error: Option<String>,
    dirty: bool,
}

impl TrackedRunProgress {
    fn new(
        session_id: &str,
        thread: ThreadKey,
        run_id: String,
        external_message_id: Option<String>,
    ) -> Self {
        let now = Instant::now();
        Self {
            target: LiveProgressTarget {
                thread,
                external_message_id,
                run_id,
            },
            started_at: now,
            last_flushed_at: now,
            stage: RunProgressStage::Starting,
            headline: Some("Starting...".to_owned()),
            thinking_preview: String::new(),
            assistant_preview: String::new(),
            recent_tools: VecDeque::new(),
            latest_stream_event: None,
            total_tokens: 0,
            interrupt_action_id: Some(session_id.to_owned()),
            interrupted: false,
            last_assistant_error: None,
            dirty: true,
        }
    }

    fn append_thinking(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.thinking_preview.push_str(text);
        if self.thinking_preview.len() > MAX_THINKING_PREVIEW_CHARS {
            let char_count = self.thinking_preview.chars().count();
            if char_count > MAX_THINKING_PREVIEW_CHARS {
                let skip = char_count - MAX_THINKING_PREVIEW_CHARS;
                if let Some((byte_idx, _)) = self.thinking_preview.char_indices().nth(skip) {
                    self.thinking_preview = self.thinking_preview[byte_idx..].to_owned();
                }
            }
        }
    }

    fn append_preview(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.assistant_preview.push_str(text);
        if self.assistant_preview.len() > MAX_ASSISTANT_PREVIEW_CHARS {
            let char_count = self.assistant_preview.chars().count();
            if char_count > MAX_ASSISTANT_PREVIEW_CHARS {
                let skip = char_count - MAX_ASSISTANT_PREVIEW_CHARS;
                if let Some((byte_idx, _)) = self.assistant_preview.char_indices().nth(skip) {
                    let tail = self.assistant_preview[byte_idx..].to_owned();
                    self.assistant_preview = format!("…{tail}");
                }
            }
        }
    }

    fn to_view(&self) -> RunProgressView {
        RunProgressView {
            stage: self.stage,
            headline: self.headline.clone(),
            assistant_preview: (!self.assistant_preview.is_empty())
                .then(|| self.assistant_preview.clone()),
            recent_tool_cards: self
                .recent_tools
                .iter()
                .map(|entry| entry.card.clone())
                .collect(),
            latest_stream_event: self.latest_stream_event.clone(),
            elapsed_ms: u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
            total_tokens: self.total_tokens,
            interrupt_action_id: self.interrupt_action_id.clone(),
        }
    }
}

async fn run_live_progress_bridge(
    state: Arc<EngineSharedState>,
    mut live_rx: mpsc::UnboundedReceiver<DaemonLiveEvent>,
    bridge_stop_signal: AbortSignal,
) {
    let mut active_runs: HashMap<String, TrackedRunProgress> = HashMap::new();
    let period = state
        .options
        .progress_throttle_interval
        .max(Duration::from_millis(10));
    let mut throttle_interval = tokio::time::interval(period);
    throttle_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            () = bridge_stop_signal.wait() => {
                break;
            }
            recv = live_rx.recv() => {
                match recv {
                    Some(event) => {
                        handle_live_progress_event(&state, &mut active_runs, event).await;
                    }
                    None => break,
                }
            }
            _ = throttle_interval.tick() => {
                // Drain any already-queued events (especially `RunFinished`) before flushing
                // non-terminal progress so a stale tick never races ahead of terminal settlement.
                while let Ok(event) = live_rx.try_recv() {
                    handle_live_progress_event(&state, &mut active_runs, event).await;
                }
                flush_dirty_runs(&state, &mut active_runs, &bridge_stop_signal).await;
            }
        }
    }

    // Drain every remaining queued event losslessly so terminal transitions aren't dropped.
    while let Ok(event) = live_rx.try_recv() {
        handle_live_progress_event(&state, &mut active_runs, event).await;
    }

    // Close any still-open non-terminal runs on shutdown without clobbering already-flushed
    // `AwaitingApproval` cards.
    for (_, mut run) in active_runs.drain() {
        if run.stage == RunProgressStage::AwaitingApproval && !run.dirty {
            continue;
        }
        run.stage = RunProgressStage::Interrupted;
        run.headline = Some("Interrupted".to_owned());
        run.interrupt_action_id = None;
        flush_terminal_progress(&state, &mut run).await;
    }
}

async fn handle_live_progress_event(
    state: &EngineSharedState,
    active_runs: &mut HashMap<String, TrackedRunProgress>,
    event: DaemonLiveEvent,
) {
    match event {
        DaemonLiveEvent::RunStarted {
            session_id,
            claim_id,
            thread,
            reply_to_message_id,
        } => {
            let Some(target_thread) = thread.or_else(|| state.host.thread_for_session(&session_id))
            else {
                return;
            };
            let run_id = claim_id.unwrap_or_else(|| session_id.clone());
            if let Some(mut previous) = active_runs.remove(&session_id)
                && previous.target.run_id != run_id
                && !(previous.stage == RunProgressStage::AwaitingApproval && !previous.dirty)
            {
                previous.stage = RunProgressStage::Interrupted;
                previous.headline = Some("Interrupted".to_owned());
                previous.interrupt_action_id = None;
                flush_terminal_progress(state, &mut previous).await;
            }
            active_runs.insert(
                session_id.clone(),
                TrackedRunProgress::new(&session_id, target_thread, run_id, reply_to_message_id),
            );
        }
        DaemonLiveEvent::TextDelta { session_id, delta } => {
            let Some(run) = ensure_tracked_run(state, active_runs, &session_id, None) else {
                return;
            };
            run.thinking_preview.clear();
            run.append_preview(&delta);
            run.stage = RunProgressStage::StreamingResponse;
            run.headline = Some("Streaming response...".to_owned());
            run.latest_stream_event = Some(StreamEvent::TextDelta {
                content_index: 0,
                delta,
            });
            run.dirty = true;
        }
        DaemonLiveEvent::ThinkingDelta { session_id, delta } => {
            let Some(run) = ensure_tracked_run(state, active_runs, &session_id, None) else {
                return;
            };
            if run.stage == RunProgressStage::AwaitingApproval {
                return;
            }
            if delta.is_empty() {
                run.thinking_preview.clear();
                run.stage = RunProgressStage::Thinking;
                if run.headline.is_none() || run.headline.as_deref() == Some("Starting...") {
                    run.headline = Some("Thinking...".to_owned());
                }
            } else {
                run.append_thinking(&delta);
                run.stage = RunProgressStage::Thinking;
                let snippet = compact_tail_snippet(&run.thinking_preview, 180);
                run.headline = Some(if snippet.is_empty() {
                    "Thinking...".to_owned()
                } else {
                    snippet
                });
                run.latest_stream_event = Some(StreamEvent::ThinkingDelta {
                    content_index: 0,
                    delta,
                });
            }
            run.dirty = true;
        }
        DaemonLiveEvent::MessageAdded {
            session_id,
            message,
        } => {
            let Some(run) = ensure_tracked_run(state, active_runs, &session_id, None) else {
                return;
            };
            if let Message::Assistant(assistant) = message.as_ref() {
                run.total_tokens = run
                    .total_tokens
                    .saturating_add(assistant.usage.total_tokens);
                if assistant.stop_reason == StopReason::Aborted {
                    run.interrupted = true;
                    run.last_assistant_error = None;
                } else if assistant.stop_reason == StopReason::Error {
                    run.interrupted = false;
                    run.last_assistant_error = assistant
                        .error_message
                        .clone()
                        .or_else(|| Some("assistant error".to_owned()));
                } else {
                    run.interrupted = false;
                    run.last_assistant_error = None;
                }
                if run.assistant_preview.is_empty() {
                    let fallback_text: String = assistant
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text(text) => Some(text.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    run.append_preview(&fallback_text);
                }
                run.dirty = true;
            }
        }
        DaemonLiveEvent::ToolStart {
            session_id,
            tool_call_id,
            tool_name,
            args_json,
        } => {
            let Some(run) = ensure_tracked_run(state, active_runs, &session_id, None) else {
                return;
            };
            let args_snippet = compact_snippet(&args_json, 120);
            let card = build_running_tool_card(&tool_name, &args_snippet);
            if let Some(existing) = run
                .recent_tools
                .iter_mut()
                .find(|entry| entry.tool_call_id == tool_call_id)
            {
                existing.args_snippet = args_snippet;
                existing.card = card;
                existing.running = true;
            } else {
                if run.recent_tools.len() >= MAX_RECENT_TOOL_CARDS {
                    run.recent_tools.pop_front();
                }
                run.recent_tools.push_back(TrackedToolCard {
                    tool_call_id,
                    args_snippet,
                    card,
                    running: true,
                });
            }
            run.stage = RunProgressStage::ExecutingTools;
            run.headline = Some(format!("Running {tool_name}..."));
            run.dirty = true;
        }
        DaemonLiveEvent::ToolEnd {
            session_id,
            tool_call_id,
            tool_name,
            output_preview,
            is_error,
        } => {
            let Some(run) = ensure_tracked_run(state, active_runs, &session_id, None) else {
                return;
            };
            let output_snippet = compact_snippet(&output_preview, 240);
            if let Some(existing) = run
                .recent_tools
                .iter_mut()
                .find(|entry| entry.tool_call_id == tool_call_id)
            {
                existing.card = build_finished_tool_card(
                    &tool_name,
                    &existing.args_snippet,
                    &output_snippet,
                    is_error,
                );
                existing.running = false;
            } else {
                if run.recent_tools.len() >= MAX_RECENT_TOOL_CARDS {
                    run.recent_tools.pop_front();
                }
                run.recent_tools.push_back(TrackedToolCard {
                    tool_call_id,
                    args_snippet: String::new(),
                    card: build_finished_tool_card(&tool_name, "", &output_snippet, is_error),
                    running: false,
                });
            }
            if !run.recent_tools.iter().any(|entry| entry.running) {
                run.stage = RunProgressStage::Thinking;
                run.headline = Some("Thinking...".to_owned());
            }
            run.dirty = true;
        }
        DaemonLiveEvent::ApprovalRequested {
            session_id,
            approval,
        } => {
            let Some(run) =
                ensure_tracked_run(state, active_runs, &session_id, approval.thread.clone())
            else {
                return;
            };
            run.stage = RunProgressStage::AwaitingApproval;
            run.headline = Some(format!("Awaiting approval: {}", approval.summary));
            run.interrupt_action_id = None;
            run.dirty = true;
            flush_terminal_progress(state, run).await;
        }
        DaemonLiveEvent::ApprovalResolved { .. } => {}
        DaemonLiveEvent::RunFinished {
            session_id,
            deferred_for_approval,
            error,
            ..
        } => {
            let Some(mut run) = active_runs.remove(&session_id) else {
                return;
            };
            if deferred_for_approval {
                if run.stage == RunProgressStage::AwaitingApproval && !run.dirty {
                    return;
                }
                run.stage = RunProgressStage::AwaitingApproval;
                if run.headline.is_none() {
                    run.headline = Some("Awaiting approval".to_owned());
                }
            } else if run.interrupted || error.as_deref().is_some_and(is_interrupt_error) {
                run.stage = RunProgressStage::Interrupted;
                run.headline = error.or_else(|| Some("Interrupted".to_owned()));
            } else if let Some(err_msg) = error.or_else(|| run.last_assistant_error.take()) {
                run.stage = RunProgressStage::Failed;
                run.headline = Some(err_msg);
            } else {
                run.stage = RunProgressStage::Completed;
                run.headline = Some("Completed".to_owned());
            }
            run.interrupt_action_id = None;
            flush_terminal_progress(state, &mut run).await;
        }
    }
}

fn ensure_tracked_run<'a>(
    state: &EngineSharedState,
    active_runs: &'a mut HashMap<String, TrackedRunProgress>,
    session_id: &str,
    fallback_thread: Option<ThreadKey>,
) -> Option<&'a mut TrackedRunProgress> {
    if !active_runs.contains_key(session_id) {
        let thread = fallback_thread.or_else(|| state.host.thread_for_session(session_id))?;
        active_runs.insert(
            session_id.to_owned(),
            TrackedRunProgress::new(session_id, thread, session_id.to_owned(), None),
        );
    }
    active_runs.get_mut(session_id)
}

fn progress_call_timeout(state: &EngineSharedState) -> Duration {
    state
        .options
        .channel_drain_timeout
        .min(MAX_PROGRESS_CALL_TIMEOUT)
        .max(MIN_PROGRESS_CALL_TIMEOUT)
}

async fn flush_dirty_runs(
    state: &EngineSharedState,
    active_runs: &mut HashMap<String, TrackedRunProgress>,
    bridge_stop_signal: &AbortSignal,
) {
    for run in active_runs.values_mut() {
        if bridge_stop_signal.is_aborted() {
            break;
        }
        let heartbeat_due = !matches!(
            run.stage,
            RunProgressStage::AwaitingApproval
                | RunProgressStage::Completed
                | RunProgressStage::Failed
                | RunProgressStage::Interrupted
        ) && run.last_flushed_at.elapsed() >= PROGRESS_HEARTBEAT_INTERVAL;
        if run.dirty || heartbeat_due {
            flush_non_terminal_progress(state, run, bridge_stop_signal.child()).await;
        }
    }
}

async fn flush_non_terminal_progress(
    state: &EngineSharedState,
    run: &mut TrackedRunProgress,
    signal: AbortSignal,
) {
    run.dirty = false;
    run.last_flushed_at = Instant::now();
    let supports_live_progress = state
        .channel_driver
        .capabilities(&run.target.thread.channel_id)
        .is_some_and(|caps| caps.live_progress);
    if !supports_live_progress {
        return;
    }
    let view = run.to_view();
    let _ = tokio::time::timeout(
        progress_call_timeout(state),
        state
            .channel_driver
            .update_live_progress(&run.target, &view, signal),
    )
    .await;
}

/// Flushes a terminal stage (`AwaitingApproval`, `Completed`, `Failed`, `Interrupted`) using
/// an independent fresh [`AbortHandle`] + bounded timeout so daemon shutdown cannot cancel an
/// already-started terminal close mid-flight.
async fn flush_terminal_progress(state: &EngineSharedState, run: &mut TrackedRunProgress) {
    run.dirty = false;
    let supports_live_progress = state
        .channel_driver
        .capabilities(&run.target.thread.channel_id)
        .is_some_and(|caps| caps.live_progress);
    if !supports_live_progress {
        return;
    }
    let view = run.to_view();
    let (call_abort, call_signal) = AbortHandle::new();
    if tokio::time::timeout(
        progress_call_timeout(state),
        state
            .channel_driver
            .update_live_progress(&run.target, &view, call_signal),
    )
    .await
    .is_err()
    {
        call_abort.abort();
    }
}

fn is_interrupt_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("interrupted")
        || lower.contains("aborted")
        || lower.contains("cancelled")
        || lower.contains("canceled")
}

fn compact_snippet(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let count = trimmed.chars().count();
    if count <= max_chars {
        trimmed.to_owned()
    } else {
        let truncated: String = trimmed.chars().take(max_chars).collect();
        format!("{truncated}…")
    }
}

fn compact_tail_snippet(raw: &str, max_chars: usize) -> String {
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return String::new();
    }
    let count = normalized.chars().count();
    if count <= max_chars {
        normalized
    } else {
        let skip = count - max_chars;
        if let Some((byte_idx, _)) = normalized.char_indices().nth(skip) {
            format!("…{}", &normalized[byte_idx..])
        } else {
            normalized
        }
    }
}

fn build_tool_header(tool_name: &str, args_snippet: &str) -> ViewLine {
    let mut spans = vec![ViewSpan::styled(
        tool_name,
        ViewStyle::semantic(SemanticColor::ToolTitle).bold(),
    )];
    if !args_snippet.is_empty() {
        spans.push(ViewSpan::styled(
            format!(" {args_snippet}"),
            ViewStyle::semantic(SemanticColor::Muted),
        ));
    }
    ViewLine::new(spans)
}

fn build_running_tool_card(tool_name: &str, args_snippet: &str) -> Presentation {
    Presentation {
        frame: FrameStyle::Plain,
        icon: Some(StatusIcon::spinner(ViewStyle::semantic(
            SemanticColor::Accent,
        ))),
        header: build_tool_header(tool_name, args_snippet),
        body: Vec::new(),
        footer: None,
        collapsible: true,
    }
}

fn build_finished_tool_card(
    tool_name: &str,
    args_snippet: &str,
    output_snippet: &str,
    is_error: bool,
) -> Presentation {
    let icon = if is_error {
        StatusIcon::symbol("✗", ViewStyle::semantic(SemanticColor::Error))
    } else {
        StatusIcon::symbol("✓", ViewStyle::semantic(SemanticColor::Success))
    };
    let body = if output_snippet.is_empty() {
        Vec::new()
    } else {
        vec![ViewBlock::Paragraph {
            text: output_snippet.to_owned(),
            style: ViewStyle::semantic(if is_error {
                SemanticColor::Error
            } else {
                SemanticColor::ToolOutput
            }),
            max_lines: Some(3),
            tail: false,
        }]
    };
    Presentation {
        frame: FrameStyle::Plain,
        icon: Some(icon),
        header: build_tool_header(tool_name, args_snippet),
        body,
        footer: None,
        collapsible: true,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct InterruptSpyHost {
        interrupted_targets: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl DaemonSessionHost for InterruptSpyHost {
        async fn execute_claim(&self, claim: InboxClaim) -> Result<HostClaimOutcome, DaemonError> {
            Ok(HostClaimOutcome {
                claim_id: claim.claim_id,
                thread: claim.thread,
                session_id: "sess-spy".to_owned(),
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
            Err(DaemonError::InvalidInput(format!("unknown {target}")))
        }

        async fn steer_or_resolve_idle_session(
            &self,
            target: &str,
            _text: &str,
        ) -> Result<(String, ThreadKey, bool), DaemonError> {
            Err(DaemonError::InvalidInput(format!("unknown {target}")))
        }

        async fn interrupt_session(&self, target: &str) -> Result<(String, bool), DaemonError> {
            self.interrupted_targets
                .lock()
                .unwrap()
                .push(target.to_owned());
            Ok(("sess-spy".to_owned(), true))
        }

        async fn release_session_lease(
            &self,
            target: &str,
        ) -> Result<SessionLeaseRelease, DaemonError> {
            Err(DaemonError::InvalidInput(format!("unknown {target}")))
        }

        async fn handoff_session(
            &self,
            thread: &ThreadKey,
            session_id_or_path: &str,
        ) -> Result<DaemonHandoffReport, DaemonError> {
            Ok(DaemonHandoffReport {
                session_id: session_id_or_path.to_owned(),
                thread: thread.clone(),
                session_jsonl_path: PathBuf::from("/tmp/spy.jsonl"),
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
    async fn notifying_inbox_sink_guards_interrupt_behind_auth_and_dedupe_and_trims_target() {
        let sandbox = tempfile::tempdir().expect("tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        pairing
            .bind_owner(
                "feishu",
                "ou_owner",
                &ThreadKey::new("feishu", "oc_dm"),
                true,
                1_000,
            )
            .expect("bind owner");

        let host = Arc::new(InterruptSpyHost::default());
        let sink = NotifyingInboxSink {
            inbox: DurableInbox::new(store.clone(), pairing.clone()),
            outbox: DurableOutbox::new(store, pairing),
            host: host.clone(),
            wake_notify: Arc::new(Notify::new()),
        };

        // 1. Non-owner ControlAction::Interrupt MUST be dropped and NEVER invoke `host.interrupt_session`.
        let non_owner_interrupt = InboundEnvelope::new(
            ThreadKey::thread("feishu", "oc_grp", "om_root_1"),
            ChannelPrincipal::new("ou_mallory").with_verified_owner(true),
            InboundKind::Control {
                action: ControlAction::Interrupt,
            },
        )
        .with_dedupe_key("ev-non-owner-stop");
        let receipt = sink
            .admit(non_owner_interrupt)
            .await
            .expect("admit non-owner");
        assert!(receipt.ignored, "non-owner interrupt must be ignored");
        assert!(
            host.interrupted_targets.lock().unwrap().is_empty(),
            "non-owner interrupt must NEVER call host.interrupt_session"
        );

        // 2. Owner-authorized queued ControlAction::Interrupt with surrounding whitespace trims
        //    channel_id, conversation_id, and thread_id before calling `host.interrupt_session`.
        let owner_interrupt = InboundEnvelope::new(
            ThreadKey::thread("  feishu  ", "  oc_grp  ", "  om_root_1  "),
            ChannelPrincipal::new("ou_owner"),
            InboundKind::Control {
                action: ControlAction::Interrupt,
            },
        )
        .with_dedupe_key("ev-owner-stop-1");
        let receipt = sink
            .admit(owner_interrupt.clone())
            .await
            .expect("admit owner");
        assert!(!receipt.ignored && !receipt.deduplicated);
        assert_eq!(
            *host.interrupted_targets.lock().unwrap(),
            vec!["feishu:oc_grp:om_root_1".to_owned()]
        );

        // 3. Deduplicated retry of the same owner interrupt MUST NOT invoke `host.interrupt_session` again.
        let dup_receipt = sink.admit(owner_interrupt).await.expect("admit duplicate");
        assert!(dup_receipt.deduplicated);
        assert_eq!(
            host.interrupted_targets.lock().unwrap().len(),
            1,
            "deduplicated interrupt must NEVER invoke host.interrupt_session again"
        );

        // 4. Owner-authorized interrupt with whitespace-only thread_id omits empty thread suffix.
        let dm_interrupt = InboundEnvelope::new(
            ThreadKey {
                channel_id: " feishu ".to_owned(),
                conversation_id: " oc_dm ".to_owned(),
                thread_id: Some("   ".to_owned()),
            },
            ChannelPrincipal::new("ou_owner"),
            InboundKind::Control {
                action: ControlAction::Interrupt,
            },
        )
        .with_dedupe_key("ev-owner-stop-2");
        let dm_receipt = sink.admit(dm_interrupt).await.expect("admit dm interrupt");
        assert!(!dm_receipt.ignored && !dm_receipt.deduplicated);
        assert_eq!(
            *host.interrupted_targets.lock().unwrap(),
            vec![
                "feishu:oc_grp:om_root_1".to_owned(),
                "feishu:oc_dm".to_owned()
            ]
        );
    }
}
