use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use super::types::{
    ChannelCapabilities, ChannelDeliveryError, ChannelPlugin, ChannelRuntimeContext,
    LiveProgressTarget, OutboundDelivery, OutboundReceipt, RunProgressView, ThreadContextMessage,
    ThreadKey,
};
use crate::unwind::{catch_async_unwind, catch_sync_unwind};
use crate::{AbortHandle, AbortSignal, PluginId, PrepareContext, PrepareError, PrepareResult};

type BoxedChannelPluginFactory =
    Box<dyn FnOnce(&PrepareContext) -> PrepareResult<Option<Arc<dyn ChannelPlugin>>> + Send>;

/// Single-use or boxed fallible factory producing a [`ChannelPlugin`] for a candidate generation.
pub struct ChannelPluginFactory(BoxedChannelPluginFactory);

impl ChannelPluginFactory {
    pub fn new<F>(factory: F) -> Self
    where
        F: FnOnce(&PrepareContext) -> PrepareResult<Option<Arc<dyn ChannelPlugin>>>
            + Send
            + 'static,
    {
        Self(Box::new(factory))
    }

    pub fn pinned(plugin: Arc<dyn ChannelPlugin>) -> Self {
        Self::new(move |_ctx| Ok(Some(plugin)))
    }

    pub(crate) fn run(
        self,
        context: &PrepareContext,
    ) -> PrepareResult<Option<Arc<dyn ChannelPlugin>>> {
        catch_sync_unwind(|| (self.0)(context)).unwrap_or_else(|panic_msg| {
            Err(PrepareError::initialization(format!(
                "channel plugin factory panicked: {panic_msg}"
            )))
        })
    }
}

impl<F> From<F> for ChannelPluginFactory
where
    F: FnOnce(&PrepareContext) -> PrepareResult<Option<Arc<dyn ChannelPlugin>>> + Send + 'static,
{
    fn from(factory: F) -> Self {
        Self::new(factory)
    }
}

/// Diagnostic recorded when a [`ChannelPlugin`] callback fails, panics, or times out draining.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelDiagnostic {
    pub plugin_id: PluginId,
    pub channel_id: String,
    pub generation: u64,
    pub message: String,
}

/// Errors returned while constructing or reloading a [`ChannelPluginDriver`] generation.
#[derive(Debug, thiserror::Error)]
pub enum ChannelDriverError {
    #[error(transparent)]
    Prepare(#[from] PrepareError),
    #[error("duplicate channel id: {0}")]
    DuplicateChannelId(String),
    #[error("duplicate channel plugin id: {0}")]
    DuplicatePluginId(String),
    #[error("empty channel id on plugin {0}")]
    EmptyChannelId(String),
}

struct RegisteredChannel {
    plugin_id: PluginId,
    channel_id: String,
    plugin: Arc<dyn ChannelPlugin>,
}

/// Immutable, generation-local channel registry published atomically by [`ChannelPluginDriver`].
struct ChannelGeneration {
    generation: u64,
    order: Vec<String>,
    by_channel_id: BTreeMap<String, RegisteredChannel>,
}

impl ChannelGeneration {
    fn build(
        generation: u64,
        plugins: Vec<Arc<dyn ChannelPlugin>>,
    ) -> Result<Self, ChannelDriverError> {
        let mut seen_channels = HashSet::with_capacity(plugins.len());
        let mut seen_plugins = HashSet::with_capacity(plugins.len());
        let mut order = Vec::with_capacity(plugins.len());
        let mut by_channel_id = BTreeMap::new();

        for plugin in plugins {
            let plugin_id = plugin.id();
            let channel_id = plugin.channel_id().to_string();
            if channel_id.trim().is_empty() {
                return Err(ChannelDriverError::EmptyChannelId(plugin_id.to_string()));
            }
            if !seen_channels.insert(channel_id.clone()) {
                return Err(ChannelDriverError::DuplicateChannelId(channel_id));
            }
            if !seen_plugins.insert(plugin_id.clone()) {
                return Err(ChannelDriverError::DuplicatePluginId(plugin_id.to_string()));
            }
            order.push(channel_id.clone());
            by_channel_id.insert(
                channel_id.clone(),
                RegisteredChannel {
                    plugin_id,
                    channel_id,
                    plugin,
                },
            );
        }

        Ok(Self {
            generation,
            order,
            by_channel_id,
        })
    }

    fn prepare<I, F>(
        generation: u64,
        context: &PrepareContext,
        factories: I,
    ) -> Result<Self, ChannelDriverError>
    where
        I: IntoIterator<Item = F>,
        F: Into<ChannelPluginFactory>,
    {
        let mut plugins = Vec::new();
        for factory in factories {
            if let Some(plugin) = factory.into().run(context)? {
                plugins.push(plugin);
            }
        }
        Self::build(generation, plugins)
    }
}

struct RunningChannelTask {
    plugin_id: PluginId,
    channel_id: String,
    generation: u64,
    handle: JoinHandle<()>,
}

struct GenerationTasks {
    abort: AbortHandle,
    signal: AbortSignal,
    started: bool,
    tasks: Vec<RunningChannelTask>,
}

impl GenerationTasks {
    fn new() -> Self {
        let (abort, signal) = AbortHandle::new();
        Self {
            abort,
            signal,
            started: false,
            tasks: Vec::new(),
        }
    }
}

impl Drop for GenerationTasks {
    fn drop(&mut self) {
        self.abort.abort();
        for task in &self.tasks {
            task.handle.abort();
        }
    }
}

/// Daemon-level singleton driver owning immutable [`ChannelPlugin`] generations and atomic swaps.
///
/// Outbound routing (`deliver`, `update_live_progress`, `read_thread_context`) snapshots the
/// current immutable generation `Arc` without holding any lock across `.await`, while lifecycle
/// transitions (`start_all`, `swap_generation`, `shutdown`) validate candidate generations
/// completely before cancelling and draining previous connections.
pub struct ChannelPluginDriver {
    active: RwLock<Arc<ChannelGeneration>>,
    lifecycle: tokio::sync::Mutex<GenerationTasks>,
    diagnostics: Arc<Mutex<Vec<ChannelDiagnostic>>>,
}

impl Default for ChannelPluginDriver {
    fn default() -> Self {
        Self::empty()
    }
}

impl ChannelPluginDriver {
    pub fn empty() -> Self {
        Self::new(Vec::new()).expect("empty ChannelPluginDriver cannot have duplicate IDs")
    }

    pub fn new(plugins: Vec<Arc<dyn ChannelPlugin>>) -> Result<Self, ChannelDriverError> {
        let generation = ChannelGeneration::build(1, plugins)?;
        Ok(Self {
            active: RwLock::new(Arc::new(generation)),
            lifecycle: tokio::sync::Mutex::new(GenerationTasks::new()),
            diagnostics: Arc::new(Mutex::new(Vec::new())),
        })
    }

    pub fn prepare<I, F>(context: &PrepareContext, factories: I) -> Result<Self, ChannelDriverError>
    where
        I: IntoIterator<Item = F>,
        F: Into<ChannelPluginFactory>,
    {
        let generation = ChannelGeneration::prepare(1, context, factories)?;
        Ok(Self {
            active: RwLock::new(Arc::new(generation)),
            lifecycle: tokio::sync::Mutex::new(GenerationTasks::new()),
            diagnostics: Arc::new(Mutex::new(Vec::new())),
        })
    }

    fn snapshot(&self) -> Arc<ChannelGeneration> {
        Arc::clone(
            &self
                .active
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn record_diagnostic(
        diagnostics: &Mutex<Vec<ChannelDiagnostic>>,
        plugin_id: PluginId,
        channel_id: String,
        generation: u64,
        message: String,
    ) {
        diagnostics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(ChannelDiagnostic {
                plugin_id,
                channel_id,
                generation,
                message,
            });
    }

    pub fn generation(&self) -> u64 {
        self.snapshot().generation
    }

    pub fn channel_ids(&self) -> Vec<String> {
        self.snapshot().order.clone()
    }

    pub fn plugin_ids(&self) -> Vec<PluginId> {
        let generation = self.snapshot();
        generation
            .order
            .iter()
            .filter_map(|channel_id| {
                generation
                    .by_channel_id
                    .get(channel_id)
                    .map(|entry| entry.plugin_id.clone())
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.snapshot().order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.snapshot().order.is_empty()
    }

    pub fn has_channel(&self, channel_id: &str) -> bool {
        self.snapshot().by_channel_id.contains_key(channel_id)
    }

    pub fn capabilities(&self, channel_id: &str) -> Option<ChannelCapabilities> {
        self.snapshot()
            .by_channel_id
            .get(channel_id)
            .map(|entry| entry.plugin.capabilities())
    }

    pub fn plugin(&self, channel_id: &str) -> Option<Arc<dyn ChannelPlugin>> {
        self.snapshot()
            .by_channel_id
            .get(channel_id)
            .map(|entry| Arc::clone(&entry.plugin))
    }

    pub fn diagnostics(&self) -> Vec<ChannelDiagnostic> {
        self.diagnostics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Starts inbound connection loops for every channel in the active generation.
    pub async fn start_all(&self, runtime: ChannelRuntimeContext) {
        let mut lifecycle = self.lifecycle.lock().await;
        if lifecycle.started {
            return;
        }
        let active = self.snapshot();
        Self::spawn_generation_tasks(&active, &mut lifecycle, runtime, &self.diagnostics);
    }

    /// Atomically prepares and validates a replacement generation, drains active connections
    /// from the retiring generation up to `drain_timeout`, swaps the active registry, and starts
    /// the replacement generation.
    ///
    /// If preparation or validation fails, the active generation and its running connections
    /// remain completely untouched.
    pub async fn swap_generation<I, F>(
        &self,
        context: &PrepareContext,
        factories: I,
        runtime: ChannelRuntimeContext,
        drain_timeout: Duration,
    ) -> Result<u64, ChannelDriverError>
    where
        I: IntoIterator<Item = F>,
        F: Into<ChannelPluginFactory>,
    {
        let mut lifecycle = self.lifecycle.lock().await;
        let next_generation_number = self.snapshot().generation + 1;
        let candidate = Arc::new(ChannelGeneration::prepare(
            next_generation_number,
            context,
            factories,
        )?);

        Self::drain_tasks(&mut lifecycle, drain_timeout, &self.diagnostics).await;

        *lifecycle = GenerationTasks::new();
        *self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::clone(&candidate);

        Self::spawn_generation_tasks(&candidate, &mut lifecycle, runtime, &self.diagnostics);
        Ok(next_generation_number)
    }

    /// Cancels and drains all running channel connections up to `drain_timeout`.
    pub async fn shutdown(&self, drain_timeout: Duration) {
        let mut lifecycle = self.lifecycle.lock().await;
        Self::drain_tasks(&mut lifecycle, drain_timeout, &self.diagnostics).await;
        *lifecycle = GenerationTasks::new();
    }

    fn spawn_generation_tasks(
        generation: &ChannelGeneration,
        lifecycle: &mut GenerationTasks,
        runtime: ChannelRuntimeContext,
        diagnostics: &Arc<Mutex<Vec<ChannelDiagnostic>>>,
    ) {
        lifecycle.started = true;
        for channel_id in &generation.order {
            let Some(entry) = generation.by_channel_id.get(channel_id) else {
                continue;
            };
            let plugin = Arc::clone(&entry.plugin);
            let plugin_id = entry.plugin_id.clone();
            let channel_name = entry.channel_id.clone();
            let gen_num = generation.generation;
            let channel_ctx = runtime.for_channel(plugin_id.clone(), channel_name.clone(), gen_num);
            let cancel = lifecycle.signal.child();
            let diagnostics_sink = Arc::clone(diagnostics);

            let task_plugin_id = plugin_id.clone();
            let task_channel_id = channel_name.clone();
            let handle = tokio::spawn(async move {
                let outcome = catch_async_unwind(|| plugin.start(channel_ctx, cancel)).await;
                match outcome {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        Self::record_diagnostic(
                            &diagnostics_sink,
                            task_plugin_id,
                            task_channel_id,
                            gen_num,
                            format!("channel start failed: {error}"),
                        );
                    }
                    Err(panic_msg) => {
                        Self::record_diagnostic(
                            &diagnostics_sink,
                            task_plugin_id,
                            task_channel_id,
                            gen_num,
                            format!("channel start panicked: {panic_msg}"),
                        );
                    }
                }
            });

            lifecycle.tasks.push(RunningChannelTask {
                plugin_id,
                channel_id: channel_name,
                generation: gen_num,
                handle,
            });
        }
    }

    async fn drain_tasks(
        lifecycle: &mut GenerationTasks,
        drain_timeout: Duration,
        diagnostics: &Mutex<Vec<ChannelDiagnostic>>,
    ) {
        lifecycle.abort.abort();
        let mut running = std::mem::take(&mut lifecycle.tasks);
        if running.is_empty() {
            return;
        }

        let drained = tokio::time::timeout(drain_timeout, async {
            for task in &mut running {
                let _ = (&mut task.handle).await;
            }
        })
        .await;

        if drained.is_err() {
            for task in running {
                if !task.handle.is_finished() {
                    Self::record_diagnostic(
                        diagnostics,
                        task.plugin_id,
                        task.channel_id,
                        task.generation,
                        format!(
                            "channel connection did not finish draining within {drain_timeout:?}; aborting task"
                        ),
                    );
                    task.handle.abort();
                    let _ = task.handle.await;
                }
            }
        }
    }

    /// Routes an Outbox item to its target channel's [`ChannelPlugin::deliver`].
    pub async fn deliver(
        &self,
        item: OutboundDelivery,
        signal: AbortSignal,
    ) -> Result<OutboundReceipt, ChannelDeliveryError> {
        let generation = self.snapshot();
        let Some(entry) = generation.by_channel_id.get(&item.target.channel_id) else {
            return Err(ChannelDeliveryError::UnknownChannel {
                channel_id: item.target.channel_id,
            });
        };
        let plugin = Arc::clone(&entry.plugin);
        let plugin_id = entry.plugin_id.clone();
        let channel_id = entry.channel_id.clone();
        let gen_num = generation.generation;

        match catch_async_unwind(|| plugin.deliver(item, signal)).await {
            Ok(result) => result,
            Err(panic_msg) => {
                let message = format!("channel deliver panicked: {panic_msg}");
                Self::record_diagnostic(
                    &self.diagnostics,
                    plugin_id,
                    channel_id,
                    gen_num,
                    message.clone(),
                );
                Err(ChannelDeliveryError::Permanent { message })
            }
        }
    }

    /// Routes a throttled live progress card update to its target channel.
    pub async fn update_live_progress(
        &self,
        target: &LiveProgressTarget,
        snapshot: &RunProgressView,
        signal: AbortSignal,
    ) -> Result<(), ChannelDeliveryError> {
        let generation = self.snapshot();
        let Some(entry) = generation.by_channel_id.get(&target.thread.channel_id) else {
            return Err(ChannelDeliveryError::UnknownChannel {
                channel_id: target.thread.channel_id.clone(),
            });
        };
        let plugin = Arc::clone(&entry.plugin);
        let plugin_id = entry.plugin_id.clone();
        let channel_id = entry.channel_id.clone();
        let gen_num = generation.generation;

        match catch_async_unwind(|| plugin.update_live_progress(target, snapshot, signal)).await {
            Ok(result) => result,
            Err(panic_msg) => {
                let message = format!("channel update_live_progress panicked: {panic_msg}");
                Self::record_diagnostic(
                    &self.diagnostics,
                    plugin_id,
                    channel_id,
                    gen_num,
                    message.clone(),
                );
                Err(ChannelDeliveryError::Permanent { message })
            }
        }
    }

    /// Routes a thread-history read request to its target channel.
    pub async fn read_thread_context(
        &self,
        thread: &ThreadKey,
        limit: usize,
        signal: AbortSignal,
    ) -> Result<Vec<ThreadContextMessage>, ChannelDeliveryError> {
        let generation = self.snapshot();
        let Some(entry) = generation.by_channel_id.get(&thread.channel_id) else {
            return Err(ChannelDeliveryError::UnknownChannel {
                channel_id: thread.channel_id.clone(),
            });
        };
        let plugin = Arc::clone(&entry.plugin);
        let plugin_id = entry.plugin_id.clone();
        let channel_id = entry.channel_id.clone();
        let gen_num = generation.generation;

        match catch_async_unwind(|| plugin.read_thread_context(thread, limit, signal)).await {
            Ok(result) => result,
            Err(panic_msg) => {
                let message = format!("channel read_thread_context panicked: {panic_msg}");
                Self::record_diagnostic(
                    &self.diagnostics,
                    plugin_id,
                    channel_id,
                    gen_num,
                    message.clone(),
                );
                Err(ChannelDeliveryError::Permanent { message })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use tokio::sync::Notify;

    use super::*;
    use crate::AbortHandle;
    use crate::channel::{
        ChannelPrincipal, InboundEnvelope, InboxAdmitError, InboxReceipt, InboxSink, OutboundLevel,
        RunProgressStage,
    };

    #[derive(Default)]
    struct CapturingInbox {
        admitted: Mutex<Vec<InboundEnvelope>>,
    }

    #[async_trait]
    impl InboxSink for CapturingInbox {
        async fn admit(&self, envelope: InboundEnvelope) -> Result<InboxReceipt, InboxAdmitError> {
            let mut guard = self.admitted.lock().unwrap();
            let id = format!("rx-{}", guard.len() + 1);
            guard.push(envelope);
            Ok(InboxReceipt::accepted(id))
        }
    }

    struct MockChannel {
        plugin_id: &'static str,
        channel_id: &'static str,
        tag: &'static str,
        events: Arc<Mutex<Vec<String>>>,
        started: Arc<Notify>,
        cancelled: Arc<AtomicBool>,
        drain_delay: Duration,
    }

    impl MockChannel {
        fn new(
            plugin_id: &'static str,
            channel_id: &'static str,
            tag: &'static str,
            events: Arc<Mutex<Vec<String>>>,
        ) -> Self {
            Self {
                plugin_id,
                channel_id,
                tag,
                events,
                started: Arc::new(Notify::new()),
                cancelled: Arc::new(AtomicBool::new(false)),
                drain_delay: Duration::from_millis(15),
            }
        }
    }

    #[async_trait]
    impl ChannelPlugin for MockChannel {
        type Options = ();

        fn id(&self) -> PluginId {
            PluginId::new(self.plugin_id)
        }

        fn channel_id(&self) -> &str {
            self.channel_id
        }

        fn capabilities(&self) -> ChannelCapabilities {
            ChannelCapabilities {
                live_progress: true,
                interactive_buttons: true,
                thread_context: true,
                attachments: false,
            }
        }

        async fn start(
            &self,
            _runtime: ChannelRuntimeContext,
            cancel: AbortSignal,
        ) -> std::result::Result<(), crate::PluginError> {
            self.events
                .lock()
                .unwrap()
                .push(format!("{}:start", self.tag));
            self.started.notify_waiters();
            cancel.wait().await;
            tokio::time::sleep(self.drain_delay).await;
            self.cancelled.store(true, Ordering::SeqCst);
            self.events
                .lock()
                .unwrap()
                .push(format!("{}:drained", self.tag));
            Ok(())
        }

        async fn deliver(
            &self,
            item: OutboundDelivery,
            _signal: AbortSignal,
        ) -> std::result::Result<OutboundReceipt, ChannelDeliveryError> {
            self.events
                .lock()
                .unwrap()
                .push(format!("{}:deliver:{}", self.tag, item.body));
            Ok(OutboundReceipt::with_message_id(format!(
                "{}:msg-1",
                self.tag
            )))
        }

        async fn update_live_progress(
            &self,
            target: &LiveProgressTarget,
            snapshot: &RunProgressView,
            _signal: AbortSignal,
        ) -> std::result::Result<(), ChannelDeliveryError> {
            self.events.lock().unwrap().push(format!(
                "{}:progress:{}:{:?}",
                self.tag, target.run_id, snapshot.stage
            ));
            Ok(())
        }

        async fn read_thread_context(
            &self,
            thread: &ThreadKey,
            limit: usize,
            _signal: AbortSignal,
        ) -> std::result::Result<Vec<ThreadContextMessage>, ChannelDeliveryError> {
            Ok(vec![ThreadContextMessage {
                external_message_id: format!("{}:{}:{}", self.tag, thread.conversation_id, limit),
                sender: ChannelPrincipal::new("alice"),
                text: format!("history from {}", self.tag),
                timestamp_ms: Some(1_700_000_000_000),
            }])
        }
    }

    #[tokio::test]
    async fn driver_rejects_duplicate_channel_ids_and_preserves_previous_generation_on_failed_swap()
    {
        let events = Arc::new(Mutex::new(Vec::new()));
        let prepare_ctx = PrepareContext::default();

        // Initial preparation with duplicate `channel_id`s fails upfront.
        let duplicate_err = ChannelPluginDriver::prepare(
            &prepare_ctx,
            [
                ChannelPluginFactory::new({
                    let events = Arc::clone(&events);
                    move |_ctx: &PrepareContext| {
                        Ok(Some(Arc::new(MockChannel::new(
                            "plugin-a", "feishu", "dup-a", events,
                        ))))
                    }
                }),
                ChannelPluginFactory::new({
                    let events = Arc::clone(&events);
                    move |_ctx: &PrepareContext| {
                        Ok(Some(Arc::new(MockChannel::new(
                            "plugin-b", "feishu", "dup-b", events,
                        ))))
                    }
                }),
            ],
        )
        .err()
        .expect("duplicate channel_id must be rejected");
        assert!(matches!(
            duplicate_err,
            ChannelDriverError::DuplicateChannelId(ref id) if id == "feishu"
        ));

        // Build and start valid generation 1.
        let gen1_plugin = Arc::new(MockChannel::new(
            "feishu-plugin",
            "feishu",
            "gen1",
            Arc::clone(&events),
        ));
        let gen1_started = Arc::clone(&gen1_plugin.started);
        let gen1_cancelled = Arc::clone(&gen1_plugin.cancelled);
        let driver =
            ChannelPluginDriver::new(vec![gen1_plugin]).expect("valid generation 1 must build");
        assert_eq!(driver.generation(), 1);

        let inbox: Arc<dyn InboxSink> = Arc::new(CapturingInbox::default());
        let runtime = ChannelRuntimeContext::new(Arc::clone(&inbox));
        let started_wait = gen1_started.notified();
        driver.start_all(runtime.clone()).await;
        started_wait.await;

        // Failed swap #1: factory returns invalid options error.
        let invalid_swap = driver
            .swap_generation(
                &prepare_ctx,
                [
                    |_ctx: &PrepareContext| -> PrepareResult<Option<Arc<dyn ChannelPlugin>>> {
                        Err(PrepareError::InvalidOptions("bad secret".to_string()))
                    },
                ],
                runtime.clone(),
                Duration::from_secs(1),
            )
            .await;
        assert!(matches!(
            invalid_swap,
            Err(ChannelDriverError::Prepare(PrepareError::InvalidOptions(_)))
        ));
        assert_eq!(driver.generation(), 1);
        assert!(
            !gen1_cancelled.load(Ordering::SeqCst),
            "failed swap must not cancel active generation 1 connection"
        );

        // Failed swap #2: candidate generation contains duplicate channel_ids.
        let dup_swap = driver
            .swap_generation(
                &prepare_ctx,
                [
                    ChannelPluginFactory::new({
                        let events = Arc::clone(&events);
                        move |_ctx: &PrepareContext| {
                            Ok(Some(Arc::new(MockChannel::new(
                                "cand-1", "feishu", "cand1", events,
                            ))))
                        }
                    }),
                    ChannelPluginFactory::new({
                        let events = Arc::clone(&events);
                        move |_ctx: &PrepareContext| {
                            Ok(Some(Arc::new(MockChannel::new(
                                "cand-2", "feishu", "cand2", events,
                            ))))
                        }
                    }),
                ],
                runtime,
                Duration::from_secs(1),
            )
            .await;
        assert!(matches!(
            dup_swap,
            Err(ChannelDriverError::DuplicateChannelId(ref id)) if id == "feishu"
        ));
        assert_eq!(driver.generation(), 1);
        assert!(
            !gen1_cancelled.load(Ordering::SeqCst),
            "duplicate candidate swap must leave generation 1 untouched"
        );

        // Verify generation 1 continues serving outbound deliveries cleanly.
        let (_abort, signal) = AbortHandle::new();
        let receipt = driver
            .deliver(
                OutboundDelivery::new(
                    "d-1",
                    ThreadKey::new("feishu", "chat-1"),
                    OutboundLevel::DirectReply,
                    "still alive",
                ),
                signal,
            )
            .await
            .expect("gen1 must still serve deliveries");
        assert_eq!(receipt.external_message_id.as_deref(), Some("gen1:msg-1"));

        driver.shutdown(Duration::from_secs(1)).await;
        assert!(gen1_cancelled.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn driver_drains_previous_connections_before_starting_next_generation() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let prepare_ctx = PrepareContext::default();

        let feishu_v1 = Arc::new(MockChannel::new(
            "feishu-plugin",
            "feishu",
            "feishu-v1",
            Arc::clone(&events),
        ));
        let webhook_v1 = Arc::new(MockChannel::new(
            "webhook-plugin",
            "webhook",
            "webhook-v1",
            Arc::clone(&events),
        ));
        let feishu_v1_started = Arc::clone(&feishu_v1.started);
        let webhook_v1_started = Arc::clone(&webhook_v1.started);

        let driver = ChannelPluginDriver::new(vec![feishu_v1, webhook_v1])
            .expect("initial multi-channel generation builds");
        let inbox: Arc<dyn InboxSink> = Arc::new(CapturingInbox::default());
        let runtime = ChannelRuntimeContext::new(inbox);

        let f_wait = feishu_v1_started.notified();
        let w_wait = webhook_v1_started.notified();
        driver.start_all(runtime.clone()).await;
        f_wait.await;
        w_wait.await;

        // Verify routing by `channel_id` across `deliver`, `update_live_progress`, and `read_thread_context`.
        let (_abort, signal) = AbortHandle::new();
        let receipt = driver
            .deliver(
                OutboundDelivery::new(
                    "deliv-1",
                    ThreadKey::new("webhook", "hook-conv"),
                    OutboundLevel::Urgent,
                    "alert body",
                ),
                signal.clone(),
            )
            .await
            .expect("webhook deliver succeeds");
        assert_eq!(
            receipt.external_message_id.as_deref(),
            Some("webhook-v1:msg-1")
        );

        driver
            .update_live_progress(
                &LiveProgressTarget {
                    thread: ThreadKey::new("feishu", "topic-42"),
                    external_message_id: Some("card-1".to_string()),
                    run_id: "run-99".to_string(),
                },
                &RunProgressView {
                    stage: RunProgressStage::ExecutingTools,
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .expect("feishu live progress succeeds");

        let history = driver
            .read_thread_context(&ThreadKey::new("feishu", "topic-42"), 5, signal.clone())
            .await
            .expect("feishu read_thread_context succeeds");
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].text, "history from feishu-v1");

        let missing = driver
            .deliver(
                OutboundDelivery::new(
                    "deliv-missing",
                    ThreadKey::new("slack", "c1"),
                    OutboundLevel::Digest,
                    "missing",
                ),
                signal.clone(),
            )
            .await;
        assert!(matches!(
            missing,
            Err(ChannelDeliveryError::UnknownChannel { ref channel_id }) if channel_id == "slack"
        ));

        // Swap to generation 2 and assert v1 connections fully drain BEFORE v2 starts.
        let feishu_v2 = Arc::new(MockChannel::new(
            "feishu-plugin",
            "feishu",
            "feishu-v2",
            Arc::clone(&events),
        ));
        let feishu_v2_started = Arc::clone(&feishu_v2.started);
        let v2_wait = feishu_v2_started.notified();
        let feishu_v2_for_factory = Arc::clone(&feishu_v2);

        let next_gen = driver
            .swap_generation(
                &prepare_ctx,
                [
                    move |_ctx: &PrepareContext| -> PrepareResult<Option<Arc<dyn ChannelPlugin>>> {
                        Ok(Some(feishu_v2_for_factory))
                    },
                ],
                runtime,
                Duration::from_secs(2),
            )
            .await
            .expect("swap to generation 2 succeeds");
        assert_eq!(next_gen, 2);
        v2_wait.await;

        let recorded = events.lock().unwrap().clone();
        let feishu_v1_drained_idx = recorded
            .iter()
            .position(|entry| entry == "feishu-v1:drained")
            .expect("feishu-v1 must drain");
        let webhook_v1_drained_idx = recorded
            .iter()
            .position(|entry| entry == "webhook-v1:drained")
            .expect("webhook-v1 must drain");
        let feishu_v2_start_idx = recorded
            .iter()
            .position(|entry| entry == "feishu-v2:start")
            .expect("feishu-v2 must start");
        assert!(
            feishu_v1_drained_idx < feishu_v2_start_idx
                && webhook_v1_drained_idx < feishu_v2_start_idx,
            "all v1 connections must finish draining before v2 starts; events: {recorded:?}"
        );

        // Removed channel (`webhook`) is no longer routable in generation 2, while `feishu` routes to v2.
        assert!(matches!(
            driver
                .deliver(
                    OutboundDelivery::new(
                        "deliv-old",
                        ThreadKey::new("webhook", "hook-conv"),
                        OutboundLevel::Urgent,
                        "gone",
                    ),
                    signal.clone(),
                )
                .await,
            Err(ChannelDeliveryError::UnknownChannel { ref channel_id }) if channel_id == "webhook"
        ));
        let v2_receipt = driver
            .deliver(
                OutboundDelivery::new(
                    "deliv-2",
                    ThreadKey::new("feishu", "topic-42"),
                    OutboundLevel::DirectReply,
                    "hello v2",
                ),
                signal,
            )
            .await
            .expect("v2 feishu deliver succeeds");
        assert_eq!(
            v2_receipt.external_message_id.as_deref(),
            Some("feishu-v2:msg-1")
        );

        driver.shutdown(Duration::from_secs(2)).await;
    }

    struct StaticMinimalChannel;

    #[crate::channel_plugin]
    impl ChannelPlugin for StaticMinimalChannel {
        fn channel_id(&self) -> &str {
            "static-minimal"
        }

        async fn start(
            &self,
            _runtime: ChannelRuntimeContext,
            _cancel: AbortSignal,
        ) -> std::result::Result<(), crate::PluginError> {
            // Intentionally ignore cancel to exercise `drain_timeout` task abortion.
            std::future::pending::<()>().await;
            Ok(())
        }

        async fn deliver(
            &self,
            _item: OutboundDelivery,
            _signal: AbortSignal,
        ) -> std::result::Result<OutboundReceipt, ChannelDeliveryError> {
            Ok(OutboundReceipt::with_message_id("static-msg-1"))
        }
    }

    #[tokio::test]
    async fn static_channel_plugin_macro_and_drain_timeout_reap_hung_connections() {
        let driver = ChannelPluginDriver::new(vec![Arc::new(StaticMinimalChannel)])
            .expect("static channel plugin builds");
        assert_eq!(driver.plugin_ids(), vec![PluginId::new("static-minimal")]);

        let inbox: Arc<dyn InboxSink> = Arc::new(CapturingInbox::default());
        driver
            .start_all(ChannelRuntimeContext::new(Arc::clone(&inbox)))
            .await;

        let (_abort, signal) = AbortHandle::new();
        // Default `update_live_progress` and `read_thread_context` are safe no-ops.
        driver
            .update_live_progress(
                &LiveProgressTarget {
                    thread: ThreadKey::new("static-minimal", "c1"),
                    external_message_id: None,
                    run_id: "r1".to_string(),
                },
                &RunProgressView::default(),
                signal.clone(),
            )
            .await
            .expect("default update_live_progress is no-op");
        let history = driver
            .read_thread_context(&ThreadKey::new("static-minimal", "c1"), 10, signal)
            .await
            .expect("default read_thread_context returns empty vec");
        assert!(history.is_empty());

        // Hung `start` loop is bounded by `drain_timeout` and records a diagnostic.
        driver.shutdown(Duration::from_millis(25)).await;
        let diagnostics = driver.diagnostics();
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("did not finish draining"));
    }

    #[tokio::test]
    async fn start_all_after_shutdown_starts_live_non_cancelled_tasks() {
        use std::sync::atomic::AtomicUsize;

        struct RestartableChannel {
            started: Arc<Notify>,
            active_connections: Arc<AtomicUsize>,
            saw_aborted_signal_on_start: Arc<AtomicBool>,
        }

        #[crate::channel_plugin]
        impl ChannelPlugin for RestartableChannel {
            fn channel_id(&self) -> &str {
                "restartable"
            }

            async fn start(
                &self,
                _runtime: ChannelRuntimeContext,
                cancel: AbortSignal,
            ) -> std::result::Result<(), crate::PluginError> {
                if cancel.is_aborted() {
                    self.saw_aborted_signal_on_start
                        .store(true, Ordering::SeqCst);
                }
                self.active_connections.fetch_add(1, Ordering::SeqCst);
                self.started.notify_waiters();
                cancel.wait().await;
                self.active_connections.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            }

            async fn deliver(
                &self,
                _item: OutboundDelivery,
                _signal: AbortSignal,
            ) -> std::result::Result<OutboundReceipt, ChannelDeliveryError> {
                Ok(OutboundReceipt::default())
            }
        }

        let started = Arc::new(Notify::new());
        let active_connections = Arc::new(AtomicUsize::new(0));
        let saw_aborted_signal_on_start = Arc::new(AtomicBool::new(false));
        let channel = Arc::new(RestartableChannel {
            started: Arc::clone(&started),
            active_connections: Arc::clone(&active_connections),
            saw_aborted_signal_on_start: Arc::clone(&saw_aborted_signal_on_start),
        });

        let driver = ChannelPluginDriver::new(vec![channel]).expect("driver builds");
        let inbox: Arc<dyn InboxSink> = Arc::new(CapturingInbox::default());
        let runtime = ChannelRuntimeContext::new(inbox);

        // First boot + shutdown.
        let first_started = started.notified();
        driver.start_all(runtime.clone()).await;
        first_started.await;
        assert_eq!(active_connections.load(Ordering::SeqCst), 1);
        assert!(!saw_aborted_signal_on_start.load(Ordering::SeqCst));

        driver.shutdown(Duration::from_secs(1)).await;
        assert_eq!(active_connections.load(Ordering::SeqCst), 0);

        // Second boot after shutdown must receive a fresh, non-aborted signal and remain live.
        let second_started = started.notified();
        driver.start_all(runtime).await;
        second_started.await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(
            !saw_aborted_signal_on_start.load(Ordering::SeqCst),
            "restarted channel must not receive an already-aborted AbortSignal"
        );
        assert_eq!(
            active_connections.load(Ordering::SeqCst),
            1,
            "restarted channel connection must remain live until next shutdown"
        );

        driver.shutdown(Duration::from_secs(1)).await;
        assert_eq!(active_connections.load(Ordering::SeqCst), 0);
    }
}
