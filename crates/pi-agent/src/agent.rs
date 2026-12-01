use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use pi_core::{
    AbortHandle, AssistantStream, Message, ModelId, ProviderId, RunId, ThinkingBudgets,
    ThinkingLevel, ToolCallId, ToolExecutionMode, UserMessage,
};
use pi_plugin::{
    BeforeAgentStartEvent, FrozenRegistries, PluginDriver, ProviderPluginDriver, RunSystemPrompt,
    SystemPromptResolver,
};
use pi_telemetry::TelemetryContext;
use pi_utils::time::unix_timestamp_ms as now_ms;
use tokio::sync::watch;

mod model_configuration;
pub use model_configuration::PreparedAgentModelConfiguration;

use crate::agent_loop::emit_run_failure_lifecycle;
use crate::event_dispatcher::{AgentEventDispatcher, AgentEventListener};
use crate::{
    AgentContext, AgentEventSink, AgentLoopConfig, AgentLoopOutcome, AgentLoopServices,
    AgentMessageQueues, AgentTurnControl, ConvertToLlm, NoopAgentTurnControl, PendingMessageQueue,
    QueueMode, StreamFn, TransformContext, run_agent_loop, run_agent_loop_continue,
};

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("agent is already processing")]
    AlreadyRunning,
    #[error("cannot reset while agent is running")]
    ResetWhileRunning,
    #[error("cannot configure while agent is running")]
    ConfigureWhileRunning,
    #[error("agent turn control has already been composed")]
    TurnControlAlreadyComposed,
    #[error("agent configuration is invalid: {0}")]
    InvalidConfiguration(String),
    #[error("agent loop failed: {0}")]
    Loop(String),
}

#[derive(Debug, Clone)]
pub enum PromptInput {
    Text(String),
    Messages(Vec<Message>),
}

impl From<&str> for PromptInput {
    fn from(value: &str) -> Self {
        Self::Text(value.to_string())
    }
}

impl From<String> for PromptInput {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<Vec<Message>> for PromptInput {
    fn from(value: Vec<Message>) -> Self {
        Self::Messages(value)
    }
}

#[derive(Debug, Clone)]
pub struct AgentStateSnapshot {
    pub system_prompt: String,
    pub provider_id: ProviderId,
    pub model_id: ModelId,
    pub thinking_level: ThinkingLevel,
    pub active_tools: Vec<String>,
    /// Immutable history shared by snapshots. Stream updates only replace the
    /// live stream handle; committed message changes use copy-on-write.
    pub messages: Arc<Vec<Message>>,
    pub is_running: bool,
    pub streaming_message: Option<AssistantStream>,
    pub pending_tool_calls: HashSet<ToolCallId>,
    pub error_message: Option<String>,
}

pub(crate) struct AgentState {
    pub(crate) context_request: Option<Arc<pi_core::ContextRequestUsage>>,
    pub(crate) prompt_contributions: Arc<Vec<pi_core::PromptContribution>>,
    pub(crate) snapshot: AgentStateSnapshot,
}

struct ActiveRun {
    abort_handle: AbortHandle,
    completion: watch::Receiver<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SubscriptionId(u64);

#[derive(Clone)]
pub struct AgentOptions {
    pub stream_fn: Option<StreamFn>,
    pub convert_to_llm: ConvertToLlm,
    pub transform_context: Option<TransformContext>,
    pub system_prompt: String,
    pub provider_id: ProviderId,
    pub model_id: ModelId,
    pub thinking_level: ThinkingLevel,
    pub thinking_budgets: Option<ThinkingBudgets>,
    pub block_images: bool,
    pub active_tools: Vec<String>,
    pub messages: Vec<Message>,
    pub tool_execution: ToolExecutionMode,
    /// Maximum tool-producing model turns per submission; None runs until completion or abort.
    pub max_tool_iterations: Option<usize>,
    pub max_parallel_tools: usize,
    pub cwd: std::path::PathBuf,
    pub steering_mode: QueueMode,
    pub follow_up_mode: QueueMode,
    pub turn_control: Arc<dyn AgentTurnControl>,
    pub telemetry: TelemetryContext,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            stream_fn: None,
            convert_to_llm: ConvertToLlm::default(),
            transform_context: None,
            system_prompt: String::new(),
            provider_id: ProviderId::new("scripted"),
            model_id: ModelId::new("test"),
            thinking_level: ThinkingLevel::Off,
            thinking_budgets: None,
            block_images: false,
            active_tools: Vec::new(),
            messages: Vec::new(),
            tool_execution: ToolExecutionMode::Parallel,
            max_tool_iterations: Some(50),
            max_parallel_tools: 8,
            cwd: std::path::PathBuf::from("."),
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::OneAtATime,
            turn_control: Arc::new(NoopAgentTurnControl),
            telemetry: TelemetryContext::noop(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AgentConfigurationPatch {
    pub convert_to_llm: Option<ConvertToLlm>,
    pub system_prompt: Option<String>,
    pub active_tools: Option<Vec<String>>,
    pub provider_id: Option<ProviderId>,
    pub model_id: Option<ModelId>,
    pub thinking_level: Option<ThinkingLevel>,
}

/// A fully validated configuration change that reserves the idle Agent until
/// it is committed or dropped. Preparing and dropping never change live state.
#[must_use = "commit the prepared configuration or drop it to leave the Agent unchanged"]
pub struct PreparedAgentConfiguration<'a> {
    inner: &'a AgentInner,
    _run_guard: tokio::sync::MutexGuard<'a, ()>,
    candidate: AgentStateSnapshot,
    runtime: Option<Arc<AgentRuntime>>,
    convert_to_llm: Option<ConvertToLlm>,
}

impl PreparedAgentConfiguration<'_> {
    pub fn configuration(&self) -> &AgentStateSnapshot {
        &self.candidate
    }

    /// Publishes only prepared values; no validation or fallible work remains.
    pub fn commit(self) {
        self.commit_with_activity_prompt(false);
    }

    /// Refreshes a base prompt after a run without discarding the activity's
    /// hook-derived prompt used by retry/compaction continuations.
    #[doc(hidden)]
    pub fn commit_preserving_activity_prompt(self) {
        self.commit_with_activity_prompt(true);
    }

    fn commit_with_activity_prompt(self, preserve_activity_prompt: bool) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(runtime) = self.runtime {
            *self
                .inner
                .runtime
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = runtime;
            if !preserve_activity_prompt {
                *self
                    .inner
                    .effective_prompt_state
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                *self
                    .inner
                    .effective_prompt
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
        }
        if let Some(converter) = self.convert_to_llm {
            *self
                .inner
                .convert_to_llm
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = converter;
        }
        if !preserve_activity_prompt {
            state.context_request = None;
        }
        state.snapshot = self.candidate;
    }
}

#[derive(Debug, Clone)]
pub struct AgentRestoreState {
    pub system_prompt: Option<String>,
    pub provider_id: ProviderId,
    pub model_id: ModelId,
    pub thinking_level: ThinkingLevel,
    pub active_tools: Vec<String>,
    pub messages: Vec<Message>,
}

#[derive(Clone)]
pub struct Agent {
    inner: Arc<AgentInner>,
}

/// Non-owning agent handle for listeners that are stored by the agent itself.
/// Using this in callbacks avoids an `Agent -> listener -> Agent` reference cycle.
#[derive(Clone)]
pub struct WeakAgent {
    inner: Weak<AgentInner>,
}

impl WeakAgent {
    pub fn state(&self) -> Option<AgentStateSnapshot> {
        self.inner.upgrade().map(|inner| Agent { inner }.state())
    }

    /// Identified inputs still awaiting a drain. Session listeners use these
    /// identities to distinguish equal-text inputs from different queues; an
    /// already-drained delivery is absent even before its message is committed.
    pub fn queued_message_ids(&self) -> Option<Vec<String>> {
        let inner = self.inner.upgrade()?;
        let mut ids = inner.steering.identities();
        ids.extend(inner.follow_up.identities());
        Some(ids)
    }
}

/// Immutable plugin/runtime dependencies captured once by each agent run.
///
/// A new value can be installed between runs so registries and plugin hooks
/// always move together as one generation.
pub struct AgentRuntime {
    prompt_resolver: Option<Arc<dyn SystemPromptResolver>>,
    prompt_contributions: Arc<Vec<pi_core::PromptContribution>>,
    default_stream_fn: StreamFn,
    generation: u64,
    system_prompt: String,
    registries: Arc<FrozenRegistries>,
    plugins: Arc<PluginDriver>,
    provider_plugins: Arc<ProviderPluginDriver>,
}

impl AgentRuntime {
    pub fn new(
        generation: u64,
        system_prompt: impl Into<String>,
        registries: Arc<FrozenRegistries>,
        plugins: Arc<PluginDriver>,
        provider_plugins: Arc<ProviderPluginDriver>,
    ) -> Self {
        Self {
            generation,
            prompt_resolver: None,
            prompt_contributions: Arc::default(),
            default_stream_fn: StreamFn::from_registries(Arc::clone(&registries)),
            system_prompt: system_prompt.into(),
            registries,
            plugins,
            provider_plugins,
        }
    }

    #[must_use]
    pub fn with_prompt_contributions(
        mut self,
        contributions: Vec<pi_core::PromptContribution>,
    ) -> Self {
        self.prompt_contributions = Arc::new(contributions);
        self
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub fn with_prompt_resolver(mut self, resolver: Option<Arc<dyn SystemPromptResolver>>) -> Self {
        self.prompt_resolver = resolver;
        self
    }

    fn run_prompt(&self, active: &[String]) -> Result<Option<RunSystemPrompt>, String> {
        self.prompt_resolver
            .as_ref()
            .map(|resolver| RunSystemPrompt::new(Arc::clone(resolver), active))
            .transpose()
    }

    /// Replaces the fallback captured by runs using this runtime generation.
    #[must_use]
    pub fn with_default_stream_fn(mut self, stream_fn: StreamFn) -> Self {
        self.default_stream_fn = stream_fn;
        self
    }

    pub fn default_stream_fn(&self) -> &StreamFn {
        &self.default_stream_fn
    }

    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    pub fn registries(&self) -> &Arc<FrozenRegistries> {
        &self.registries
    }

    pub fn plugins(&self) -> &Arc<PluginDriver> {
        &self.plugins
    }

    pub fn provider_plugins(&self) -> &Arc<ProviderPluginDriver> {
        &self.provider_plugins
    }

    fn with_system_prompt(&self, system_prompt: String) -> Self {
        Self {
            prompt_resolver: self.prompt_resolver.clone(),
            prompt_contributions: self.prompt_contributions.clone(),
            default_stream_fn: self.default_stream_fn.clone(),
            generation: self.generation,
            system_prompt,
            registries: Arc::clone(&self.registries),
            plugins: Arc::clone(&self.plugins),
            provider_plugins: Arc::clone(&self.provider_plugins),
        }
    }
}

pub(crate) type RegisteredListeners = Vec<(SubscriptionId, Arc<dyn AgentEventListener>)>;

struct AgentInner {
    state: Arc<Mutex<AgentState>>,
    run_gate: tokio::sync::Mutex<()>,
    active_run: Mutex<Option<ActiveRun>>,
    steering: Arc<PendingMessageQueue>,
    follow_up: Arc<PendingMessageQueue>,
    listeners: Arc<RwLock<RegisteredListeners>>,
    next_subscription: AtomicU64,
    runtime: RwLock<Arc<AgentRuntime>>,
    session_id: RwLock<Option<String>>,
    effective_prompt: RwLock<Option<String>>,
    effective_prompt_state: RwLock<Option<RunSystemPrompt>>,
    convert_to_llm: RwLock<ConvertToLlm>,
    composed_turn_control: RwLock<Option<Arc<dyn AgentTurnControl>>>,
    config: AgentOptions,
}

struct QueueAdapter {
    steering: Arc<PendingMessageQueue>,
    follow_up: Arc<PendingMessageQueue>,
    skip_next_steering_poll: AtomicBool,
}

impl AgentMessageQueues for QueueAdapter {
    fn drain_steering(&self) -> Vec<Message> {
        if self.skip_next_steering_poll.swap(false, Ordering::AcqRel) {
            return Vec::new();
        }
        self.steering.drain()
    }

    fn drain_follow_up(&self) -> Vec<Message> {
        self.follow_up.drain()
    }
}

impl Agent {
    pub fn set_session_id(&self, session_id: Option<String>) {
        *self
            .inner
            .session_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = session_id;
    }

    pub fn session_id(&self) -> Option<String> {
        self.inner
            .session_id
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn thinking_budgets(&self) -> Option<ThinkingBudgets> {
        self.inner.config.thinking_budgets
    }

    pub fn convert_to_llm(&self) -> ConvertToLlm {
        self.inner
            .convert_to_llm
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn downgrade(&self) -> WeakAgent {
        WeakAgent {
            inner: Arc::downgrade(&self.inner),
        }
    }

    pub fn new(
        options: AgentOptions,
        registries: Arc<FrozenRegistries>,
        plugins: Arc<PluginDriver>,
    ) -> Self {
        let runtime = Arc::new(AgentRuntime::new(
            0,
            options.system_prompt.clone(),
            registries,
            plugins,
            Arc::new(
                ProviderPluginDriver::new(Vec::new())
                    .expect("an empty provider plugin driver is always valid"),
            ),
        ));
        Self::with_runtime(options, runtime)
    }

    pub fn with_runtime(options: AgentOptions, runtime: Arc<AgentRuntime>) -> Self {
        let snapshot = AgentStateSnapshot {
            system_prompt: runtime.system_prompt().to_string(),
            provider_id: options.provider_id.clone(),
            model_id: options.model_id.clone(),
            thinking_level: options.thinking_level,
            active_tools: options.active_tools.clone(),
            messages: Arc::new(options.messages.clone()),
            is_running: false,
            streaming_message: None,
            pending_tool_calls: HashSet::new(),
            error_message: None,
        };
        Self {
            inner: Arc::new(AgentInner {
                state: Arc::new(Mutex::new(AgentState {
                    snapshot,
                    context_request: None,
                    prompt_contributions: Arc::default(),
                })),
                run_gate: tokio::sync::Mutex::new(()),
                active_run: Mutex::new(None),
                steering: Arc::new(PendingMessageQueue::new(options.steering_mode)),
                follow_up: Arc::new(PendingMessageQueue::new(options.follow_up_mode)),
                listeners: Arc::new(RwLock::new(Vec::new())),
                next_subscription: AtomicU64::new(1),
                runtime: RwLock::new(runtime),
                session_id: RwLock::new(None),
                effective_prompt: RwLock::new(None),
                effective_prompt_state: RwLock::new(None),
                convert_to_llm: RwLock::new(options.convert_to_llm.clone()),
                composed_turn_control: RwLock::new(None),
                config: options,
            }),
        }
    }

    /// Permanently composes one product controller over the configured controller.
    ///
    /// This is a construction seam for an owning product such as an agent
    /// session. Composition is restricted to an idle agent and may happen only
    /// once for the lifetime of that agent.
    pub fn compose_turn_control<F>(&self, compose: F) -> Result<(), AgentError>
    where
        F: FnOnce(Arc<dyn AgentTurnControl>) -> Arc<dyn AgentTurnControl>,
    {
        let _run_guard = self
            .inner
            .run_gate
            .try_lock()
            .map_err(|_| AgentError::ConfigureWhileRunning)?;
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.snapshot.is_running {
            return Err(AgentError::ConfigureWhileRunning);
        }
        let mut composed = self
            .inner
            .composed_turn_control
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if composed.is_some() {
            return Err(AgentError::TurnControlAlreadyComposed);
        }
        *composed = Some(compose(Arc::clone(&self.inner.config.turn_control)));
        Ok(())
    }

    fn active_turn_control(&self) -> Arc<dyn AgentTurnControl> {
        self.inner
            .composed_turn_control
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .cloned()
            .unwrap_or_else(|| Arc::clone(&self.inner.config.turn_control))
    }

    pub async fn prompt(
        &self,
        input: impl Into<PromptInput>,
    ) -> Result<AgentLoopOutcome, AgentError> {
        let prompts = match input.into() {
            PromptInput::Text(text) => {
                vec![Message::User(UserMessage::text(text, now_ms()))]
            }
            PromptInput::Messages(messages) => messages,
        };
        self.run(
            RunKind::Prompt {
                messages: prompts,
                skip_initial_steering_poll: false,
            },
            true,
        )
        .await
    }

    pub async fn continue_run(&self) -> Result<AgentLoopOutcome, AgentError> {
        self.run(RunKind::Continue, true).await
    }

    /// Continue a session-owned activity using its last effective prompt and input preparation.
    pub async fn continue_activity(&self) -> Result<AgentLoopOutcome, AgentError> {
        self.run(RunKind::Continue, false).await
    }

    pub fn steer(&self, message: Message) {
        self.inner.steering.enqueue(message);
    }

    pub fn follow_up(&self, message: Message) {
        self.inner.follow_up.enqueue(message);
    }

    /// Session-owned identities allow editing undelivered input without matching text.
    pub fn enqueue_identified(
        &self,
        id: String,
        message: Message,
        destination: crate::QueueDestination,
    ) {
        let queue = match destination {
            crate::QueueDestination::Steering => &self.inner.steering,
            crate::QueueDestination::FollowUp => &self.inner.follow_up,
        };
        queue.enqueue_with_id(Some(id), message);
    }

    /// Commits an owner transaction while excluding consumption of this queue.
    /// Returns false if any expected item has already been consumed or replaced.
    pub fn replace_identified_queue<E>(
        &self,
        destination: crate::QueueDestination,
        expected: &[String],
        replacement: Vec<(String, Message)>,
        commit: impl FnOnce() -> Result<(), E>,
    ) -> Result<bool, E> {
        let queue = match destination {
            crate::QueueDestination::Steering => &self.inner.steering,
            crate::QueueDestination::FollowUp => &self.inner.follow_up,
        };
        queue.replace_identified(expected, replacement, commit)
    }

    /// Inspect pending steering followed by follow-up messages without consuming them.
    pub fn peek_queued_messages(&self) -> Vec<Message> {
        let mut messages = self.inner.steering.peek();
        messages.extend(self.inner.follow_up.peek());
        messages
    }

    pub fn has_queued_messages(&self) -> bool {
        self.inner.steering.has_items() || self.inner.follow_up.has_items()
    }

    pub fn clear_all_queues(&self) {
        self.inner.steering.clear();
        self.inner.follow_up.clear();
    }

    pub fn steering_mode(&self) -> QueueMode {
        self.inner.steering.mode()
    }

    pub fn set_steering_mode(&self, mode: QueueMode) {
        self.inner.steering.set_mode(mode);
    }

    pub fn follow_up_mode(&self) -> QueueMode {
        self.inner.follow_up.mode()
    }

    pub fn set_follow_up_mode(&self, mode: QueueMode) {
        self.inner.follow_up.set_mode(mode);
    }

    pub fn abort(&self) {
        if let Some(active) = self
            .inner
            .active_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            active.abort_handle.abort();
        }
    }

    pub async fn wait_for_idle(&self) {
        let mut completion = self
            .inner
            .active_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|active| active.completion.clone());
        if let Some(receiver) = completion.as_mut() {
            while !*receiver.borrow() {
                if receiver.changed().await.is_err() {
                    break;
                }
            }
        }
    }

    pub fn state(&self) -> AgentStateSnapshot {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot
            .clone()
    }

    /// Most recent effective model request, without retaining its raw prompt or schemas.
    pub fn context_request_usage(&self) -> Option<Arc<pi_core::ContextRequestUsage>> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .context_request
            .clone()
    }

    /// Last effective run prompt, including plugin contributions, without re-running hooks.
    pub fn effective_system_prompt(&self) -> String {
        let state = self
            .inner
            .effective_prompt_state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(state) = state
            && let Ok(state) = state.with_active_tools(&self.state().active_tools)
        {
            return state.text().to_string();
        }
        let prompt = self
            .inner
            .effective_prompt
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        prompt.unwrap_or_else(|| self.runtime().system_prompt().to_string())
    }

    pub fn render_system_prompt_options(
        &self,
        options: Arc<serde_json::value::RawValue>,
    ) -> Result<String, AgentError> {
        let state = self
            .runtime()
            .run_prompt(&self.state().active_tools)
            .map_err(AgentError::InvalidConfiguration)?
            .ok_or_else(|| {
                AgentError::InvalidConfiguration(
                    "This system prompt does not expose mutable rendering options".into(),
                )
            })?;
        state
            .with_options(options)
            .map(|state| state.text().to_string())
            .map_err(AgentError::InvalidConfiguration)
    }

    /// Returns whether a run is active without cloning transcript state.
    pub fn is_running(&self) -> bool {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot
            .is_running
    }

    /// Returns the selected provider and model without cloning transcript state.
    pub fn model_selection(&self) -> (ProviderId, ModelId) {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            state.snapshot.provider_id.clone(),
            state.snapshot.model_id.clone(),
        )
    }

    /// Returns the active thinking level without cloning transcript state.
    pub fn thinking_level(&self) -> ThinkingLevel {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot
            .thinking_level
    }

    pub fn runtime(&self) -> Arc<AgentRuntime> {
        Arc::clone(
            &self
                .inner
                .runtime
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    pub fn telemetry_context(&self) -> TelemetryContext {
        self.inner.config.telemetry.clone()
    }

    /// Installs a complete runtime generation after the active run settles.
    /// The previous generation remains untouched if it is incompatible with
    /// the agent's current provider or active tool selection.
    pub async fn replace_runtime(&self, runtime: Arc<AgentRuntime>) -> Result<(), AgentError> {
        self.replace_runtime_transaction(runtime, || {}).await
    }

    /// Installs a runtime and commits its owning product generation while the
    /// runtime publication lock is held. Readers therefore observe the old or
    /// new generation as a whole, never a mixture of the two.
    pub async fn replace_runtime_transaction<F>(
        &self,
        runtime: Arc<AgentRuntime>,
        commit: F,
    ) -> Result<(), AgentError>
    where
        F: FnOnce(),
    {
        let _run_guard = self.inner.run_gate.lock().await;
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        validate_runtime_selection(&state.snapshot, &runtime)?;
        let mut published = self
            .inner
            .runtime
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.context_request = None;
        state.snapshot.system_prompt = runtime.system_prompt().to_string();
        *published = runtime;
        *self
            .inner
            .effective_prompt_state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .inner
            .effective_prompt
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        commit();
        Ok(())
    }

    pub fn configure(&self, patch: AgentConfigurationPatch) -> Result<(), AgentError> {
        self.prepare_configuration(patch)?.commit();
        Ok(())
    }

    pub fn prepare_configuration(
        &self,
        patch: AgentConfigurationPatch,
    ) -> Result<PreparedAgentConfiguration<'_>, AgentError> {
        let run_guard = self
            .inner
            .run_gate
            .try_lock()
            .map_err(|_| AgentError::ConfigureWhileRunning)?;
        let runtime = self.runtime();
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.snapshot.is_running {
            return Err(AgentError::ConfigureWhileRunning);
        }
        if let Some(tools) = &patch.active_tools {
            validate_active_tools(tools, &runtime)?;
        }
        if let Some(provider_id) = &patch.provider_id
            && runtime.registries().provider(provider_id).is_none()
        {
            return Err(AgentError::InvalidConfiguration(format!(
                "unknown provider: {provider_id}"
            )));
        }
        let mut candidate = state.snapshot.clone();
        let next_runtime = patch.system_prompt.map(|system_prompt| {
            candidate.system_prompt = system_prompt.clone();
            Arc::new(runtime.with_system_prompt(system_prompt))
        });
        if let Some(active_tools) = patch.active_tools {
            candidate.active_tools = active_tools;
        }
        if let Some(provider_id) = patch.provider_id {
            candidate.provider_id = provider_id;
        }
        if let Some(model_id) = patch.model_id {
            candidate.model_id = model_id;
        }
        if let Some(thinking_level) = patch.thinking_level {
            candidate.thinking_level = thinking_level;
        }
        Ok(PreparedAgentConfiguration {
            inner: &self.inner,
            _run_guard: run_guard,
            candidate,
            runtime: next_runtime,
            convert_to_llm: patch.convert_to_llm,
        })
    }

    /// Replace projected conversation messages between provider runs, preserving queued input,
    /// the effective activity prompt and the current model/tool configuration.
    pub fn replace_context_messages(&self, messages: Vec<Message>) -> Result<(), AgentError> {
        let _run_guard = self
            .inner
            .run_gate
            .try_lock()
            .map_err(|_| AgentError::ConfigureWhileRunning)?;
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.snapshot.is_running {
            return Err(AgentError::ConfigureWhileRunning);
        }
        state.context_request = None;
        state.snapshot.messages = Arc::new(messages);
        Ok(())
    }

    /// Replaces all persisted agent state while preserving transient runtime
    /// dependencies. Restore is only available while idle and validates the
    /// selected provider and tools against the active runtime generation.
    pub fn restore(&self, restored: AgentRestoreState) -> Result<(), AgentError> {
        let _run_guard = self
            .inner
            .run_gate
            .try_lock()
            .map_err(|_| AgentError::ConfigureWhileRunning)?;
        let runtime = self.runtime();
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.snapshot.is_running {
            return Err(AgentError::ConfigureWhileRunning);
        }
        validate_active_tools(&restored.active_tools, &runtime)?;
        let candidate = AgentStateSnapshot {
            system_prompt: restored
                .system_prompt
                .clone()
                .unwrap_or_else(|| runtime.system_prompt().to_string()),
            provider_id: restored.provider_id,
            model_id: restored.model_id,
            thinking_level: restored.thinking_level,
            active_tools: restored.active_tools,
            messages: Arc::new(restored.messages),
            is_running: false,
            streaming_message: None,
            pending_tool_calls: HashSet::new(),
            error_message: None,
        };
        validate_runtime_selection(&candidate, &runtime)?;
        if let Some(system_prompt) = restored.system_prompt {
            *self
                .inner
                .runtime
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Arc::new(runtime.with_system_prompt(system_prompt));
        }
        state.context_request = None;
        state.snapshot = candidate;
        *self
            .inner
            .effective_prompt_state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .inner
            .effective_prompt
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.inner.steering.clear();
        self.inner.follow_up.clear();
        Ok(())
    }

    pub fn subscribe(&self, listener: Arc<dyn AgentEventListener>) -> SubscriptionId {
        let id = SubscriptionId(self.inner.next_subscription.fetch_add(1, Ordering::Relaxed));
        self.inner
            .listeners
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((id, listener));
        id
    }

    pub fn unsubscribe(&self, id: SubscriptionId) -> bool {
        let mut listeners = self
            .inner
            .listeners
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = listeners.len();
        listeners.retain(|(candidate, _)| *candidate != id);
        before != listeners.len()
    }

    pub fn reset(&self) -> Result<(), AgentError> {
        let _run_guard = self
            .inner
            .run_gate
            .try_lock()
            .map_err(|_| AgentError::ResetWhileRunning)?;
        if self.is_running() {
            return Err(AgentError::ResetWhileRunning);
        }
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.context_request = None;
        state.snapshot.messages = Arc::default();
        state.snapshot.streaming_message = None;
        state.snapshot.pending_tool_calls.clear();
        state.snapshot.error_message = None;
        *self
            .inner
            .effective_prompt_state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .inner
            .effective_prompt
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.inner.steering.clear();
        self.inner.follow_up.clear();
        Ok(())
    }

    /// Removes only the terminal failed assistant from live context before a
    /// product-owned retry. Persistence remains the session layer's concern,
    /// and pending steering/follow-up queues are deliberately preserved.
    pub fn remove_last_failed_assistant(&self) -> Result<bool, AgentError> {
        let _run_guard = self
            .inner
            .run_gate
            .try_lock()
            .map_err(|_| AgentError::ConfigureWhileRunning)?;
        if self.is_running() {
            return Err(AgentError::ConfigureWhileRunning);
        }
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let failed = matches!(
            state.snapshot.messages.last(),
            Some(Message::Assistant(message))
                if matches!(message.stop_reason, pi_core::StopReason::Error | pi_core::StopReason::Length)
        );
        if failed {
            Arc::make_mut(&mut state.snapshot.messages).pop();
            state.snapshot.error_message = None;
        }
        Ok(failed)
    }

    async fn run(
        &self,
        kind: RunKind,
        prepare_input: bool,
    ) -> Result<AgentLoopOutcome, AgentError> {
        let _run_guard = self
            .inner
            .run_gate
            .try_lock()
            .map_err(|_| AgentError::AlreadyRunning)?;
        let kind = match kind {
            RunKind::Continue => match self.state().messages.last() {
                None => return Err(AgentError::Loop("agent context is empty".to_string())),
                Some(Message::Assistant(_)) => {
                    let steering = self.inner.steering.drain();
                    if !steering.is_empty() {
                        RunKind::Prompt {
                            messages: steering,
                            // The selected steering item is already the prompt for this
                            // run. Leave the next one-at-a-time item queued until the
                            // first response completes.
                            skip_initial_steering_poll: true,
                        }
                    } else {
                        let follow_up = self.inner.follow_up.drain();
                        if follow_up.is_empty() {
                            return Err(AgentError::Loop(
                                "cannot continue from an assistant message".to_string(),
                            ));
                        }
                        RunKind::Prompt {
                            messages: follow_up,
                            skip_initial_steering_poll: false,
                        }
                    }
                }
                Some(_) => RunKind::Continue,
            },
            kind => kind,
        };
        let runtime = self.runtime();
        let run_id = RunId::next();
        let (abort_handle, abort_signal) = AbortHandle::new();
        let (completion_sender, completion) = watch::channel(false);
        *self
            .inner
            .active_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ActiveRun {
            abort_handle,
            completion,
        });
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.context_request = None;
            state.snapshot.is_running = true;
            state.snapshot.streaming_message = None;
            state.snapshot.error_message = None;
        }

        let snapshot = self.state();
        let prompt_state = if prepare_input {
            match runtime.run_prompt(&snapshot.active_tools) {
                Ok(state) => state,
                Err(error) => {
                    self.finish_active_run(&completion_sender);
                    return Err(AgentError::InvalidConfiguration(error));
                }
            }
        } else {
            self.inner
                .effective_prompt_state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        };
        let input_messages = match &kind {
            RunKind::Prompt { messages, .. } => messages.clone(),
            RunKind::Continue => Vec::new(),
        };
        let hook = if prepare_input {
            match runtime
                .plugins()
                .before_agent_start(
                    &run_id,
                    &self.inner.config.cwd,
                    &abort_signal,
                    BeforeAgentStartEvent {
                        system_prompt: prompt_state.as_ref().map_or_else(
                            || runtime.system_prompt().to_string(),
                            |state| state.text().to_string(),
                        ),
                        prompt_state,
                        input_messages,
                        active_tools: snapshot.active_tools.clone(),
                        provider_id: snapshot.provider_id.clone(),
                        model_id: snapshot.model_id.clone(),
                    },
                )
                .await
            {
                Ok(hook) => hook,
                Err(error) => {
                    self.finish_active_run(&completion_sender);
                    return Err(AgentError::Loop(error.to_string()));
                }
            }
        } else {
            pi_plugin::BeforeAgentStartPatch {
                prompt_contributions: Vec::new(),
                system_prompt: Some(self.effective_system_prompt()),
                prompt_state,
                messages: Vec::new(),
            }
        };
        if prepare_input {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut contributions = hook.prompt_state.as_ref().map_or_else(
                || runtime.prompt_contributions.as_ref().clone(),
                |prompt| prompt.contributions().to_vec(),
            );
            contributions.extend(hook.prompt_contributions);
            state.prompt_contributions = Arc::new(contributions);
        }
        let active_tools = hook
            .prompt_state
            .as_ref()
            .map_or(snapshot.active_tools, |state| state.active_tools().to_vec());
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot
            .active_tools
            .clone_from(&active_tools);
        *self
            .inner
            .effective_prompt_state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook.prompt_state.clone();
        let context = AgentContext {
            system_prompt: hook
                .system_prompt
                .unwrap_or_else(|| runtime.system_prompt().to_string()),
            messages: snapshot.messages.as_ref().clone(),
            active_tools,
        };
        let selected = self.state();
        let turn_control = self.live_model_turn_control(&selected);
        let config = AgentLoopConfig {
            prompt_state: hook.prompt_state,
            stream_fn: self.inner.config.stream_fn.clone(),
            convert_to_llm: self.convert_to_llm(),
            transform_context: self.inner.config.transform_context.clone(),
            provider_id: selected.provider_id,
            model_id: selected.model_id,
            thinking_level: selected.thinking_level,
            thinking_budgets: self.inner.config.thinking_budgets,
            block_images: self.inner.config.block_images,
            tool_execution: self.inner.config.tool_execution,
            max_tool_iterations: self.inner.config.max_tool_iterations,
            max_parallel_tools: self.inner.config.max_parallel_tools,
            cwd: self.inner.config.cwd.clone(),
            session_id: self.session_id(),
        };
        *self
            .inner
            .effective_prompt
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(context.system_prompt.clone());
        let queue_adapter: Arc<dyn AgentMessageQueues> = Arc::new(QueueAdapter {
            steering: Arc::clone(&self.inner.steering),
            follow_up: Arc::clone(&self.inner.follow_up),
            skip_next_steering_poll: AtomicBool::new(matches!(
                &kind,
                RunKind::Prompt {
                    skip_initial_steering_poll: true,
                    ..
                }
            )),
        });
        let events = self.event_sink(run_id.clone(), Arc::clone(runtime.plugins()));
        let services = AgentLoopServices {
            default_stream_fn: Some(runtime.default_stream_fn().clone()),
            generation: runtime.generation(),
            registries: Arc::clone(runtime.registries()),
            plugins: Arc::clone(runtime.plugins()),
            provider_plugins: Arc::clone(runtime.provider_plugins()),
            queues: queue_adapter,
            turn_control,
            telemetry: self.inner.config.telemetry.clone(),
            events: Arc::clone(&events),
        };
        let failure_config = config.clone();
        let failure_signal = abort_signal.clone();
        let result = match kind {
            RunKind::Prompt { mut messages, .. } => {
                messages.extend(hook.messages);
                run_agent_loop(run_id, messages, context, config, services, abort_signal).await
            }
            RunKind::Continue if hook.messages.is_empty() => {
                run_agent_loop_continue(run_id, context, config, services, abort_signal).await
            }
            RunKind::Continue => {
                run_agent_loop(
                    run_id,
                    hook.messages,
                    context,
                    config,
                    services,
                    abort_signal,
                )
                .await
            }
        };

        if let Err(error) = &result {
            emit_run_failure_lifecycle(&events, &failure_signal, &failure_config, error).await;
        }
        if let Ok(outcome) = &result {
            *self
                .inner
                .effective_prompt
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(outcome.final_context.system_prompt.clone());
        }

        self.finish_active_run(&completion_sender);
        result.map_err(|error| AgentError::Loop(error.to_string()))
    }

    fn finish_active_run(&self, completion_sender: &watch::Sender<bool>) {
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.snapshot.is_running = false;
            state.snapshot.streaming_message = None;
            state.snapshot.pending_tool_calls.clear();
        }
        self.inner
            .active_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let _ = completion_sender.send(true);
    }

    fn event_sink(&self, run_id: RunId, plugins: Arc<PluginDriver>) -> Arc<dyn AgentEventSink> {
        Arc::new(AgentEventDispatcher::new(
            Arc::clone(&self.inner.state),
            Arc::clone(&self.inner.listeners),
            plugins,
            run_id,
            self.inner.config.cwd.clone(),
            self.active_turn_control(),
            Arc::clone(self.runtime().registries()),
        ))
    }
}

fn validate_runtime_selection(
    snapshot: &AgentStateSnapshot,
    runtime: &AgentRuntime,
) -> Result<(), AgentError> {
    let unknown_tools = snapshot
        .active_tools
        .iter()
        .filter(|tool| runtime.registries().tool(tool).is_none())
        .cloned()
        .collect::<Vec<_>>();
    if !unknown_tools.is_empty() {
        return Err(AgentError::InvalidConfiguration(format!(
            "active tools are unavailable in generation {}: {}",
            runtime.generation(),
            unknown_tools.join(", ")
        )));
    }
    if runtime
        .registries()
        .provider(&snapshot.provider_id)
        .is_none()
    {
        return Err(AgentError::InvalidConfiguration(format!(
            "provider {} is unavailable in generation {}",
            snapshot.provider_id,
            runtime.generation()
        )));
    }
    Ok(())
}

fn validate_active_tools(tools: &[String], runtime: &AgentRuntime) -> Result<(), AgentError> {
    let mut seen = HashSet::new();
    for tool in tools {
        if !seen.insert(tool) {
            return Err(AgentError::InvalidConfiguration(format!(
                "duplicate active tool: {tool}"
            )));
        }
        if runtime.registries().tool(tool).is_none() {
            return Err(AgentError::InvalidConfiguration(format!(
                "unknown active tool: {tool}"
            )));
        }
    }
    Ok(())
}

enum RunKind {
    Prompt {
        messages: Vec<Message>,
        skip_initial_steering_poll: bool,
    },
    Continue,
}
