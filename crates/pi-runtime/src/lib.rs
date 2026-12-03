#![forbid(unsafe_code)]
use pi_core::{WorkspaceSnapshot, WorkspaceSpec};

mod ephemeral;
mod models;
mod prompt;
mod summarization;

pub use prompt::{
    DiagnosticKind, PreparedSystemPrompt, PromptContext, PromptOutput, ResourceDiagnostic,
    SystemPrompt, SystemPromptFactory, SystemPromptRenderer,
};

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use futures::StreamExt;
use pi_agent::{
    Agent, AgentConfigurationPatch, AgentLoopOutcome, AgentOptions, AgentRestoreState,
    AgentRuntime, AgentStateSnapshot, PreparedAgentConfiguration, PreparedAgentModelConfiguration,
    PromptInput, StreamAssembler,
};
use pi_core::{
    AbortHandle, AbortSignal, AssistantMessage, ContentBlock, ImageContent, Message, ModelId,
    ModelSelection, ModelSpec, PluginId, ProviderId, RunId, StreamEvent, TextContent,
    ThinkingBudgets, ThinkingLevel, UserMessage,
};
use pi_plugin::{
    AgentSettledEvent, CommandContext, CommandOutcome, CommandSource, CommandSpec, ContextParts,
    InputEvent, InputPatch, InputSource, InputStreamingBehavior, Plugin, PluginContext,
    PluginContextEpoch, PluginContextHandle, PluginContextScope, PluginDiagnostic,
    ProviderCallContext, ProviderPlugin, ProviderRequest, RegistriesBuilder,
    is_retryable_provider_error_message,
};
use pi_utils::time::unix_timestamp_ms as now_ms;

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("runtime build failed: {0}")]
    Build(String),
    #[error("agent failed: {0}")]
    Agent(String),
    #[error("unknown tools: {0}")]
    UnknownTools(String),
    #[error("command {command} failed: {message}")]
    Command { command: String, message: String },
    #[error("input processing failed: {0}")]
    Input(String),
    #[error("runtime is busy with another operation")]
    Busy,
    #[error("provider operation failed: {0}")]
    Provider(String),
    #[error("provider stream assembly failed: {0}")]
    Assembly(String),
    #[error("runtime operation was aborted")]
    Aborted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReloadReport {
    pub previous_generation: u64,
    pub generation: u64,
    pub plugin_order: Vec<PluginId>,
    pub provider_plugin_order: Vec<PluginId>,
    pub resource_diagnostics: Vec<ResourceDiagnostic>,
}

#[derive(Debug, Clone)]
pub struct RuntimeCompletionRequest {
    pub system_prompt: String,
    pub messages: Vec<Message>,
    pub model: Option<ModelSelection>,
    pub thinking_level: ThinkingLevel,
    pub thinking_budgets: Option<ThinkingBudgets>,
    pub max_output_tokens: Option<u64>,
    /// Request-local cache override; absent preserves provider defaults.
    pub cache_retention: Option<pi_plugin::CacheRetention>,
    /// Explicit provider routing identity; absent preserves the parent session affinity.
    pub routing_session_id: Option<String>,
}

/// A selection change prepared against one immutable runtime generation.
#[derive(Debug, Clone, Default)]
pub struct RuntimeConfigurationPatch {
    pub model: Option<ModelSelection>,
    pub thinking_level: Option<ThinkingLevel>,
    pub active_tools: Option<Vec<String>>,
}

/// Reserves generation and Agent configuration until journal persistence has
/// succeeded. Dropping this value leaves configuration and prompt metadata intact.
#[must_use = "commit the prepared configuration or drop it to roll back"]
pub struct PreparedRuntimeConfiguration<'a> {
    _reload_guard: Option<tokio::sync::MutexGuard<'a, ()>>,
    agent: PreparedConfigurationAgent<'a>,
    generation: Arc<RuntimeGeneration>,
    prompt_options: Option<Option<Arc<serde_json::value::RawValue>>>,
}

enum PreparedConfigurationAgent<'a> {
    Idle(PreparedAgentConfiguration<'a>),
    Model(PreparedAgentModelConfiguration<'a>),
}

impl PreparedRuntimeConfiguration<'_> {
    pub fn configuration(&self) -> &AgentStateSnapshot {
        match &self.agent {
            PreparedConfigurationAgent::Idle(agent) => agent.configuration(),
            PreparedConfigurationAgent::Model(agent) => agent.configuration(),
        }
    }

    /// The caller may persist this configuration before publishing it. No
    /// fallible work or callbacks run after persistence.
    pub fn commit(self) {
        if let Some(options) = self.prompt_options {
            *self
                .generation
                .prompt_options
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = options;
        }
        match self.agent {
            PreparedConfigurationAgent::Idle(agent) => agent.commit(),
            PreparedConfigurationAgent::Model(agent) => agent.commit(),
        }
    }
}

/// Retry policy for standalone completions such as compaction and abandoned-
/// branch summaries. Normal assistant turns remain session-owned because each
/// failed message must be persisted before retrying.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletionRetryPolicy {
    pub enabled: bool,
    pub max_retries: u32,
    pub base_delay_ms: u64,
}

/// Retry progress for an isolated completion. Product adapters supply the operation's meaning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionRetryEvent {
    Scheduled {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    AttemptStart,
    Finished,
}

pub enum TextSubmissionOutcome {
    Handled,
    Agent(Box<AgentLoopOutcome>),
}

/// Command/input-hook output prepared for delivery to an already active run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueuedTextOutcome {
    Handled,
    Message {
        generation: u64,
        display_text: String,
        text: String,
        images: Vec<ImageContent>,
    },
}

/// A text submission whose command and input-hook preprocessing has completed
/// under a generation lease, but whose agent run has not started yet.
pub enum PreparedTextSubmission {
    Handled,
    Agent(PreparedRuntimePrompt),
}

pub struct PreparedRuntimePrompt {
    runtime: PiRuntime,
    _reload_guard: tokio::sync::OwnedMutexGuard<()>,
    generation: u64,
    display_text: String,
    text: String,
    images: Vec<ImageContent>,
    timestamp_ms: i64,
}

/// A structured prompt prepared under one generation lease.
///
/// Session orchestration installs its durable operation record before calling
/// [`Self::run`], so live steering cannot race ahead of that record.
pub struct PreparedRuntimeMessages {
    runtime: PiRuntime,
    _reload_guard: tokio::sync::OwnedMutexGuard<()>,
    generation: u64,
    messages: Vec<Message>,
}

impl PreparedRuntimePrompt {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn display_text(&self) -> &str {
        &self.display_text
    }

    pub fn images(&self) -> &[ImageContent] {
        &self.images
    }

    /// The exact prepared input, including the timestamp reused by the Agent.
    /// Session hosts can persist this value before starting the run.
    pub fn user_message(&self) -> UserMessage {
        input_user_message(self.text.clone(), self.images.clone(), self.timestamp_ms)
    }

    pub async fn run(self) -> Result<AgentLoopOutcome, RuntimeError> {
        self.runtime
            .prompt_locked(PromptInput::Messages(vec![Message::User(
                input_user_message(self.text, self.images, self.timestamp_ms),
            )]))
            .await
    }
}

impl PreparedRuntimeMessages {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub async fn run(self) -> Result<AgentLoopOutcome, RuntimeError> {
        self.runtime
            .prompt_locked(PromptInput::Messages(self.messages))
            .await
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeRestoreState {
    pub provider_id: ProviderId,
    pub model_id: ModelId,
    pub thinking_level: ThinkingLevel,
    pub active_tools: Vec<String>,
    pub messages: Vec<Message>,
}

type PluginFactory = Arc<dyn Fn() -> Result<Arc<dyn Plugin>, String> + Send + Sync>;
type ProviderPluginFactory = Arc<dyn Fn() -> Result<Arc<dyn ProviderPlugin>, String> + Send + Sync>;

type PluginPreparation =
    Arc<dyn Fn(&WorkspaceSnapshot) -> Result<Option<Arc<dyn Plugin>>, String> + Send + Sync>;
type ProviderPluginPreparation = Arc<
    dyn Fn(&WorkspaceSnapshot) -> Result<Option<Arc<dyn ProviderPlugin>>, String> + Send + Sync,
>;

enum PluginSource {
    Pinned(Arc<dyn Plugin>),
    Factory(PluginFactory),
    Prepared(PluginPreparation),
}

impl PluginSource {
    fn prepare(&self, workspace: &WorkspaceSnapshot) -> Result<Option<Arc<dyn Plugin>>, String> {
        match self {
            Self::Pinned(plugin) => Ok(Some(Arc::clone(plugin))),
            Self::Factory(factory) => factory().map(Some),
            Self::Prepared(factory) => factory(workspace),
        }
    }
}

enum ProviderPluginSource {
    Pinned(Arc<dyn ProviderPlugin>),
    Factory(ProviderPluginFactory),
    Prepared(ProviderPluginPreparation),
}

impl ProviderPluginSource {
    fn prepare(
        &self,
        workspace: &WorkspaceSnapshot,
    ) -> Result<Option<Arc<dyn ProviderPlugin>>, String> {
        match self {
            Self::Pinned(plugin) => Ok(Some(Arc::clone(plugin))),
            Self::Factory(factory) => factory().map(Some),
            Self::Prepared(factory) => factory(workspace),
        }
    }
}

enum ToolSelection {
    Explicit(Vec<String>),
    ExplicitWithRestoredAdditions {
        tools: Vec<String>,
        additions: Vec<String>,
    },
    AllRegistered,
    Restored(Vec<String>),
}

pub struct PiRuntimeBuilder {
    plugin_sources: Vec<PluginSource>,
    provider_plugin_sources: Vec<ProviderPluginSource>,
    agent_options: AgentOptions,
    initial_tools: Option<ToolSelection>,
    workspace: Option<WorkspaceSnapshot>,
    system_prompt: Option<SystemPrompt>,
    supplemental_diagnostics: Vec<ResourceDiagnostic>,
    completion_retry_policy: Option<CompletionRetryPolicy>,
    plugin_context: Arc<dyn PluginContext>,
    execution_origin: pi_plugin::SessionExecutionOrigin,
    allowed_tools: Option<Vec<String>>,
}

impl Default for PiRuntimeBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl PiRuntimeBuilder {
    pub fn new() -> Self {
        Self {
            plugin_sources: Vec::new(),
            provider_plugin_sources: Vec::new(),
            agent_options: AgentOptions::default(),
            initial_tools: None,
            workspace: None,
            system_prompt: None,
            supplemental_diagnostics: Vec::new(),
            completion_retry_policy: None,
            plugin_context: Arc::new(pi_plugin::UnavailablePluginContext),
            execution_origin: pi_plugin::SessionExecutionOrigin::User,
            allowed_tools: None,
        }
    }

    /// Transient host provenance. Plugins decide which policies apply to it.
    pub fn execution_origin(mut self, origin: pi_plugin::SessionExecutionOrigin) -> Self {
        self.execution_origin = origin;
        self
    }

    /// Restricts tool registration for every generation, independently of the active selection.
    /// Commands and providers remain available. Repeated scopes can only narrow access.
    pub fn allowed_tools(mut self, mut tools: Vec<String>) -> Self {
        if let Some(previous) = &self.allowed_tools {
            tools.retain(|name| previous.contains(name));
        }
        self.allowed_tools = Some(tools);
        self
    }

    pub fn plugin(mut self, plugin: impl Plugin + 'static) -> Self {
        self.plugin_sources
            .push(PluginSource::Pinned(Arc::new(plugin)));
        self
    }

    pub fn plugin_arc(mut self, plugin: Arc<dyn Plugin>) -> Self {
        self.plugin_sources.push(PluginSource::Pinned(plugin));
        self
    }

    /// Registers a reusable factory. A fresh plugin instance is created for
    /// the initial generation and every subsequent runtime reload.
    pub fn plugin_factory<F, P>(mut self, factory: F) -> Self
    where
        F: Fn() -> P + Send + Sync + 'static,
        P: Plugin + 'static,
    {
        self.plugin_sources
            .push(PluginSource::Factory(Arc::new(move || {
                Ok(Arc::new(factory()))
            })));
        self
    }

    /// Registers a reusable fallible factory. Failed preparation aborts the
    /// reload before the active generation is changed.
    pub fn try_plugin_factory<F, P, E>(mut self, factory: F) -> Self
    where
        F: Fn() -> Result<P, E> + Send + Sync + 'static,
        P: Plugin + 'static,
        E: std::fmt::Display,
    {
        self.plugin_sources
            .push(PluginSource::Factory(Arc::new(move || {
                factory()
                    .map(|plugin| Arc::new(plugin) as Arc<dyn Plugin>)
                    .map_err(|error| error.to_string())
            })));
        self
    }

    /// Registers a type-erased, fallible agent plugin factory.
    ///
    /// Dynamic plugin adapters use this seam to retain generation-local
    /// reconstruction without exposing the runtime's internal source type.
    pub fn try_plugin_arc_factory<F, E>(mut self, factory: F) -> Self
    where
        F: Fn() -> Result<Arc<dyn Plugin>, E> + Send + Sync + 'static,
        E: std::fmt::Display,
    {
        self.plugin_sources
            .push(PluginSource::Factory(Arc::new(move || {
                factory().map_err(|error| error.to_string())
            })));
        self
    }

    /// Prepares typed plugin configuration once per candidate generation.
    ///
    /// The host supplies its agent profile directory and resolved project trust;
    /// the runtime supplies the candidate workspace. Plugins own their configuration
    /// and file layout.
    pub fn prepare_plugin<P>(
        mut self,
        agent_dir: impl Into<PathBuf>,
        project_trusted: bool,
        options: P::Options,
    ) -> Self
    where
        P: Plugin + 'static,
        P::Options: Clone,
    {
        let agent_dir = agent_dir.into();
        self.plugin_sources
            .push(PluginSource::Prepared(Arc::new(move |workspace| {
                P::prepare(
                    &pi_plugin::PrepareContext::new(workspace.clone(), &agent_dir, project_trusted),
                    options.clone(),
                )
                .map(|plugin| plugin.map(|plugin| Arc::new(plugin) as Arc<dyn Plugin>))
                .map_err(|error| error.to_string())
            })));
        self
    }

    /// Type-erased preparation seam for optional native plugins.
    pub fn try_prepared_plugin_arc_factory<F, E>(mut self, factory: F) -> Self
    where
        F: Fn() -> Result<Option<Arc<dyn Plugin>>, E> + Send + Sync + 'static,
        E: std::fmt::Display,
    {
        self.plugin_sources
            .push(PluginSource::Prepared(Arc::new(move |_| {
                factory().map_err(|error| error.to_string())
            })));
        self
    }

    pub fn try_prepared_provider_plugin_arc_factory<F, E>(mut self, factory: F) -> Self
    where
        F: Fn() -> Result<Option<Arc<dyn ProviderPlugin>>, E> + Send + Sync + 'static,
        E: std::fmt::Display,
    {
        self.provider_plugin_sources
            .push(ProviderPluginSource::Prepared(Arc::new(move |_| {
                factory().map_err(|error| error.to_string())
            })));
        self
    }

    /// Preparation seam for adapters that need the complete candidate environment.
    pub fn try_prepared_plugin_workspace_factory<F, E>(mut self, factory: F) -> Self
    where
        F: Fn(&WorkspaceSnapshot) -> Result<Option<Arc<dyn Plugin>>, E> + Send + Sync + 'static,
        E: std::fmt::Display,
    {
        self.plugin_sources
            .push(PluginSource::Prepared(Arc::new(move |workspace| {
                factory(workspace).map_err(|error| error.to_string())
            })));
        self
    }

    pub fn try_prepared_provider_workspace_factory<F, E>(mut self, factory: F) -> Self
    where
        F: Fn(&WorkspaceSnapshot) -> Result<Option<Arc<dyn ProviderPlugin>>, E>
            + Send
            + Sync
            + 'static,
        E: std::fmt::Display,
    {
        self.provider_plugin_sources
            .push(ProviderPluginSource::Prepared(Arc::new(move |workspace| {
                factory(workspace).map_err(|error| error.to_string())
            })));
        self
    }

    pub fn provider_plugin(mut self, plugin: impl ProviderPlugin + 'static) -> Self {
        self.provider_plugin_sources
            .push(ProviderPluginSource::Pinned(Arc::new(plugin)));
        self
    }

    pub fn provider_plugin_arc(mut self, plugin: Arc<dyn ProviderPlugin>) -> Self {
        self.provider_plugin_sources
            .push(ProviderPluginSource::Pinned(plugin));
        self
    }

    /// Registers a reusable provider plugin factory. A fresh provider plugin
    /// instance is prepared for the initial generation and every reload.
    pub fn provider_plugin_factory<F, P>(mut self, factory: F) -> Self
    where
        F: Fn() -> P + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
    {
        self.provider_plugin_sources
            .push(ProviderPluginSource::Factory(Arc::new(move || {
                Ok(Arc::new(factory()))
            })));
        self
    }

    /// Registers a fallible provider plugin factory. A failed preparation
    /// leaves the active runtime generation unchanged.
    pub fn try_provider_plugin_factory<F, P, E>(mut self, factory: F) -> Self
    where
        F: Fn() -> Result<P, E> + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
        E: std::fmt::Display,
    {
        self.provider_plugin_sources
            .push(ProviderPluginSource::Factory(Arc::new(move || {
                factory()
                    .map(|plugin| Arc::new(plugin) as Arc<dyn ProviderPlugin>)
                    .map_err(|error| error.to_string())
            })));
        self
    }

    /// Registers a type-erased, fallible provider plugin factory.
    ///
    /// This is the provider/catalog counterpart to
    /// [`Self::try_plugin_arc_factory`].
    pub fn try_provider_plugin_arc_factory<F, E>(mut self, factory: F) -> Self
    where
        F: Fn() -> Result<Arc<dyn ProviderPlugin>, E> + Send + Sync + 'static,
        E: std::fmt::Display,
    {
        self.provider_plugin_sources
            .push(ProviderPluginSource::Factory(Arc::new(move || {
                factory().map_err(|error| error.to_string())
            })));
        self
    }

    pub fn agent_options(mut self, options: AgentOptions) -> Self {
        self.agent_options = options;
        self
    }

    /// Selects every direct tool for the initial generation, in name order.
    /// Deferred tools stay registered and can be selected explicitly or loaded
    /// through discovery. The historical method name refers to default tools.
    /// Selection happens after registration and before the first prompt render.
    /// Later reloads retain the active selection, including explicitly disabled tools.
    /// Without this opt-in, `AgentOptions.active_tools` supplies the initial selection.
    pub fn all_tools_active(mut self) -> Self {
        self.initial_tools = Some(ToolSelection::AllRegistered);
        self
    }

    /// Restores a saved selection before the first prompt render. Tools no longer registered
    /// are removed and duplicates retain their first position, matching session restoration.
    /// This is distinct from strict caller-supplied `AgentOptions.active_tools`.
    pub fn restored_active_tools(mut self, tools: Vec<String>) -> Self {
        self.initial_tools = Some(ToolSelection::Restored(tools));
        self
    }

    /// Uses strict caller defaults for a legacy journal without a saved selection, then
    /// appends registered restoration additions before the first prompt render.
    pub fn active_tools_with_restored_additions(
        mut self,
        tools: Vec<String>,
        additions: Vec<String>,
    ) -> Self {
        self.initial_tools =
            Some(ToolSelection::ExplicitWithRestoredAdditions { tools, additions });
        self
    }

    /// Configures either an exact final prompt or domain-owned prompt assembly.
    /// Without this, `AgentOptions.system_prompt` remains the final low-level prompt.
    pub fn system_prompt(mut self, system_prompt: SystemPrompt) -> Self {
        self.system_prompt = Some(system_prompt);
        self
    }

    /// Adds product-owned, presentation-neutral diagnostics to every runtime
    /// generation alongside resource loader diagnostics.
    pub fn supplemental_diagnostics(
        mut self,
        diagnostics: impl IntoIterator<Item = ResourceDiagnostic>,
    ) -> Self {
        self.supplemental_diagnostics.extend(diagnostics);
        self
    }

    pub fn completion_retry_policy(mut self, policy: CompletionRetryPolicy) -> Self {
        self.completion_retry_policy = Some(policy);
        self
    }

    /// Installs the product context whose restricted views are attached to
    /// native and JavaScript callbacks in every runtime generation.
    pub fn plugin_context(mut self, context: Arc<dyn PluginContext>) -> Self {
        self.plugin_context = context;
        self
    }

    /// Sets the complete execution environment; cwd options become its compatibility projection.
    pub fn workspace(mut self, workspace: impl Into<WorkspaceSnapshot>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    pub fn build(mut self) -> Result<PiRuntime, RuntimeError> {
        let workspace = self
            .workspace
            .unwrap_or_else(|| WorkspaceSpec::from_cwd(&self.agent_options.cwd).snapshot());
        self.agent_options.cwd = workspace.cwd().to_path_buf();
        let blueprint = Arc::new(RuntimeBlueprint {
            plugin_sources: self.plugin_sources,
            provider_plugin_sources: self.provider_plugin_sources,
            system_prompt: self.system_prompt,
            fallback_system_prompt: self.agent_options.system_prompt.clone(),
            supplemental_diagnostics: self.supplemental_diagnostics,
            completion_retry_policy: self.completion_retry_policy,
            plugin_context: self.plugin_context,
            execution_origin: self.execution_origin,
            allowed_tools: self.allowed_tools,
            workspace: workspace.clone(),
        });
        let (generation, active_tools) = build_generation(
            &blueprint,
            1,
            self.initial_tools.unwrap_or_else(|| {
                ToolSelection::Explicit(std::mem::take(&mut self.agent_options.active_tools))
            }),
        )?;
        let generation = Arc::new(generation);
        self.agent_options.active_tools = active_tools;
        self.agent_options.system_prompt = generation.agent.system_prompt().to_string();
        let agent = Agent::with_runtime(self.agent_options, Arc::clone(&generation.agent));
        Ok(PiRuntime {
            agent,
            workspace,
            blueprint,
            generation: Arc::new(RwLock::new(generation)),
            reload_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }
}

struct RuntimeBlueprint {
    plugin_sources: Vec<PluginSource>,
    provider_plugin_sources: Vec<ProviderPluginSource>,
    system_prompt: Option<SystemPrompt>,
    fallback_system_prompt: String,
    supplemental_diagnostics: Vec<ResourceDiagnostic>,
    completion_retry_policy: Option<CompletionRetryPolicy>,
    plugin_context: Arc<dyn PluginContext>,
    execution_origin: pi_plugin::SessionExecutionOrigin,
    allowed_tools: Option<Vec<String>>,
    workspace: WorkspaceSnapshot,
}

struct RuntimeGeneration {
    discovery_prompt_dirty: std::sync::atomic::AtomicBool,
    agent: Arc<AgentRuntime>,
    prompt: Option<PreparedSystemPrompt>,
    prompt_options: Mutex<Option<Arc<serde_json::value::RawValue>>>,
    resource_diagnostics: Vec<ResourceDiagnostic>,
    plugin_context_epoch: PluginContextEpoch,
}

impl Drop for RuntimeGeneration {
    fn drop(&mut self) {
        self.plugin_context_epoch.retire();
    }
}

fn build_generation(
    blueprint: &RuntimeBlueprint,
    generation: u64,
    selection: ToolSelection,
) -> Result<(RuntimeGeneration, Vec<String>), RuntimeError> {
    let prepared_prompt = match &blueprint.system_prompt {
        Some(SystemPrompt::Dynamic(factory)) => Some(
            factory
                .prepare(&blueprint.workspace)
                .map_err(RuntimeError::Build)?,
        ),
        _ => None,
    };
    let mut diagnostics = blueprint.supplemental_diagnostics.clone();
    if let Some(prompt) = &prepared_prompt {
        diagnostics.extend(prompt.diagnostics.clone());
    }

    let mut plugins = Vec::with_capacity(blueprint.plugin_sources.len());
    for (index, source) in blueprint.plugin_sources.iter().enumerate() {
        if let Some(plugin) = source.prepare(&blueprint.workspace).map_err(|message| {
            RuntimeError::Build(format!("plugin source {index} failed: {message}"))
        })? {
            plugins.push(plugin);
        }
    }
    let mut provider_plugins = Vec::with_capacity(blueprint.provider_plugin_sources.len());
    for (index, source) in blueprint.provider_plugin_sources.iter().enumerate() {
        if let Some(plugin) = source.prepare(&blueprint.workspace).map_err(|message| {
            RuntimeError::Build(format!("provider plugin source {index} failed: {message}"))
        })? {
            provider_plugins.push(plugin);
        }
    }
    let plugin_context_epoch = PluginContextEpoch::with_workspace(
        Arc::clone(&blueprint.plugin_context),
        Some(blueprint.workspace.clone()),
    );
    let (driver, provider_driver, registries) = RegistriesBuilder::new()
        .register_plugin_sets_with_context(plugins, provider_plugins, plugin_context_epoch.clone())
        .map_err(|error| RuntimeError::Build(error.to_string()))?;
    let driver = Arc::new(driver);
    let provider_driver = Arc::new(provider_driver);
    let registries = Arc::new(registries);
    let mut active_tools = match selection {
        ToolSelection::AllRegistered => registries
            .default_tool_specs()
            .into_iter()
            .map(|spec| spec.name)
            .collect(),
        ToolSelection::Explicit(tools) => tools,
        ToolSelection::ExplicitWithRestoredAdditions {
            mut tools,
            additions,
        } => {
            registries
                .tool_specs(&tools)
                .map_err(|error| RuntimeError::Build(error.to_string()))?;
            tools.extend(
                additions
                    .into_iter()
                    .filter(|tool| registries.tool(tool).is_some()),
            );
            let mut seen = std::collections::HashSet::new();
            tools.retain(|tool| seen.insert(tool.clone()));
            tools
        }
        ToolSelection::Restored(mut tools) => {
            let mut seen = std::collections::HashSet::new();
            tools.retain(|tool| registries.tool(tool).is_some() && seen.insert(tool.clone()));
            tools
        }
    };
    // Validate explicit selections even when the prompt is an exact final string.
    registries
        .tool_specs(&active_tools)
        .map_err(|error| RuntimeError::Build(error.to_string()))?;

    let registries = if let Some(allowed) = &blueprint.allowed_tools {
        let scoped = Arc::new(registries.with_allowed_tools(allowed));
        active_tools.retain(|name| scoped.tool(name).is_some());
        scoped
    } else {
        registries
    };

    let output = match (&blueprint.system_prompt, &prepared_prompt) {
        (_, Some(prompt)) => {
            assemble_prompt(prompt, &active_tools, &blueprint.workspace, &registries)?
        }
        (Some(SystemPrompt::Final(prompt)), _) => PromptOutput::new(prompt.clone()),
        _ => PromptOutput::new(blueprint.fallback_system_prompt.clone()),
    };
    Ok((
        RuntimeGeneration {
            discovery_prompt_dirty: std::sync::atomic::AtomicBool::new(false),
            agent: Arc::new(
                AgentRuntime::new(
                    generation,
                    output.system_prompt,
                    Arc::clone(&registries),
                    driver,
                    Arc::clone(&provider_driver),
                )
                .with_prompt_contributions(
                    prepared_prompt
                        .as_ref()
                        .map(|prompt| prompt.prompt_contributions.clone())
                        .unwrap_or_default(),
                )
                .with_prompt_resolver(prepared_prompt.as_ref().map(|prompt| {
                    prompt.resolver(blueprint.workspace.clone(), Arc::clone(&registries))
                })),
            ),
            prompt: prepared_prompt,
            prompt_options: Mutex::new(output.options),
            resource_diagnostics: diagnostics,
            plugin_context_epoch,
        },
        active_tools,
    ))
}

fn assemble_prompt(
    prompt: &PreparedSystemPrompt,
    active_tools: &[String],
    workspace: &WorkspaceSnapshot,
    registries: &pi_plugin::FrozenRegistries,
) -> Result<PromptOutput, RuntimeError> {
    let loadout = registries
        .prepare_tool_loadout(active_tools)
        .map_err(|error| RuntimeError::Build(error.to_string()))?;
    let available_tools = registries.all_tool_specs();
    prompt
        .render(PromptContext {
            workspace,
            selected_tools: active_tools,
            active_tools: &loadout.tools,
            available_tools: &available_tools,
            hidden_tools: &loadout.hidden_tools,
        })
        .map_err(RuntimeError::Build)
}

fn parse_command(input: &str) -> Option<(&str, &str)> {
    let command = input.strip_prefix('/')?;
    if command.is_empty() {
        return None;
    }
    let split = command.find(char::is_whitespace);
    Some(match split {
        Some(index) => (&command[..index], command[index..].trim()),
        None => (command, ""),
    })
}

fn completion_result_is_retryable(result: &Result<AssistantMessage, RuntimeError>) -> bool {
    match result {
        Ok(message) if message.stop_reason == pi_core::StopReason::Error => message
            .error_message
            .as_deref()
            .is_some_and(is_retryable_provider_error_message),
        Err(RuntimeError::Provider(message) | RuntimeError::Assembly(message)) => {
            is_retryable_provider_error_message(message)
        }
        Ok(_) | Err(_) => false,
    }
}

#[derive(Clone)]
pub struct PiRuntime {
    agent: Agent,
    workspace: WorkspaceSnapshot,
    blueprint: Arc<RuntimeBlueprint>,
    generation: Arc<RwLock<Arc<RuntimeGeneration>>>,
    reload_lock: Arc<tokio::sync::Mutex<()>>,
}

impl PiRuntime {
    pub fn builder() -> PiRuntimeBuilder {
        PiRuntimeBuilder::new()
    }

    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    pub fn workspace(&self) -> &WorkspaceSnapshot {
        &self.workspace
    }

    pub fn cwd(&self) -> &std::path::Path {
        self.workspace.cwd()
    }

    pub fn execution_origin(&self) -> pi_plugin::SessionExecutionOrigin {
        self.blueprint.execution_origin
    }

    /// The immutable unified plugin set used by this generation's Agent and Session hooks.
    pub fn plugin_driver(&self) -> Arc<pi_plugin::PluginDriver> {
        Arc::clone(self.current_generation().agent.plugins())
    }

    /// Observe failures from both executable hook families in this generation.
    pub fn observe_plugin_diagnostics(
        &self,
        observer: pi_plugin::PluginDiagnosticObserver,
    ) -> Vec<pi_plugin::PluginDiagnosticSubscription> {
        let generation = self.current_generation();
        vec![
            generation
                .agent
                .plugins()
                .observe_diagnostics(observer.clone()),
            generation
                .agent
                .provider_plugins()
                .observe_diagnostics(observer),
        ]
    }

    pub fn plugin_order(&self) -> Vec<PluginId> {
        self.current_generation().agent.plugins().plugin_order()
    }

    pub fn provider_plugin_order(&self) -> Vec<PluginId> {
        self.current_generation()
            .agent
            .provider_plugins()
            .plugin_order()
    }

    pub fn context_parts(&self) -> ContextParts {
        self.current_generation().agent.plugins().context_parts()
    }

    #[doc(hidden)]
    pub fn plugin_context_handle(&self, scope: PluginContextScope) -> PluginContextHandle {
        self.current_generation().plugin_context_epoch.handle(scope)
    }

    pub fn retire_plugin_context(&self) {
        self.current_generation().plugin_context_epoch.retire();
    }

    pub fn models(&self) -> Vec<ModelSpec> {
        self.current_generation().agent.registries().model_specs()
    }

    pub fn available_models(&self) -> Vec<ModelSpec> {
        self.current_generation()
            .agent
            .registries()
            .model_runtime()
            .available_models()
    }

    pub fn provider_statuses(&self) -> Vec<pi_plugin::ProviderStatus> {
        self.current_generation()
            .agent
            .registries()
            .model_runtime()
            .provider_statuses()
    }

    pub fn provider_name(&self, provider: &ProviderId) -> Option<String> {
        self.current_generation()
            .agent
            .registries()
            .provider_name(provider)
    }

    pub fn model(&self, provider: &ProviderId, model: &ModelId) -> Option<ModelSpec> {
        self.current_generation()
            .agent
            .registries()
            .model(provider, model)
            .cloned()
    }

    pub fn resolve_model_reference(
        &self,
        current_provider: &ProviderId,
        reference: &str,
    ) -> Option<ModelSpec> {
        self.current_generation()
            .agent
            .registries()
            .model_runtime()
            .resolve_reference(current_provider, reference)
    }

    pub fn resolve_available_model_reference(
        &self,
        current_provider: &ProviderId,
        reference: &str,
    ) -> Option<ModelSpec> {
        self.current_generation()
            .agent
            .registries()
            .model_runtime()
            .resolve_available_reference(current_provider, reference)
    }

    pub fn provider_is_available(&self, provider: &ProviderId) -> bool {
        self.current_generation()
            .agent
            .registries()
            .provider(provider)
            .is_some_and(|provider| provider.availability().is_available())
    }

    pub fn has_provider(&self, provider: &ProviderId) -> bool {
        self.current_generation()
            .agent
            .registries()
            .provider(provider)
            .is_some()
    }

    pub fn generation(&self) -> u64 {
        self.current_generation().agent.generation()
    }

    pub fn resource_diagnostics(&self) -> Vec<ResourceDiagnostic> {
        self.current_generation().resource_diagnostics.clone()
    }

    pub fn plugin_diagnostics(&self) -> Vec<PluginDiagnostic> {
        let generation = self.current_generation();
        let mut diagnostics = generation.agent.plugins().diagnostics();
        diagnostics.extend(generation.agent.provider_plugins().diagnostics());
        diagnostics
    }

    pub fn prompt_options(&self) -> Option<Arc<serde_json::value::RawValue>> {
        self.current_generation()
            .prompt_options
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn resource_options(&self) -> Option<Arc<serde_json::value::RawValue>> {
        self.current_generation()
            .prompt
            .as_ref()
            .and_then(|prompt| prompt.resource_options.clone())
    }

    pub fn command_specs(&self) -> Vec<CommandSpec> {
        self.current_generation().agent.registries().command_specs()
    }

    pub fn command_completions(&self) -> Vec<pi_plugin::CommandCompletions> {
        self.current_generation()
            .agent
            .registries()
            .command_completions()
    }

    pub fn command_catalog(&self) -> Vec<pi_plugin::CommandCatalogEntry> {
        self.current_generation()
            .agent
            .registries()
            .command_catalog()
    }

    pub fn tool_specs(&self) -> Vec<pi_core::ToolSpec> {
        self.current_generation()
            .agent
            .registries()
            .all_tool_specs()
    }

    pub fn tool_infos(&self) -> Vec<pi_plugin::ToolInfo> {
        self.current_generation().agent.registries().tool_infos()
    }

    /// Registered tools whose discovery exposure declares them by default.
    pub fn default_tool_specs(&self) -> Vec<pi_core::ToolSpec> {
        self.current_generation()
            .agent
            .registries()
            .default_tool_specs()
    }

    /// Runs input hooks directly. Full text submissions dispatch extension
    /// commands first and expand resource commands after this hook chain.
    pub async fn process_input(
        &self,
        input: impl Into<String>,
    ) -> Result<InputPatch, RuntimeError> {
        self.process_input_event(InputEvent {
            text: input.into(),
            images: None,
            source: InputSource::Interactive,
            streaming_behavior: None,
        })
        .await
    }

    pub async fn process_input_event(&self, event: InputEvent) -> Result<InputPatch, RuntimeError> {
        let _reload_guard = self.reload_lock.lock().await;
        let runtime = self.agent.runtime();
        let (_, signal) = AbortHandle::new();
        runtime
            .plugins()
            .input(self.cwd(), &signal, event)
            .await
            .map_err(|error| RuntimeError::Input(error.to_string()))
    }

    /// Executes a registered slash command. Returns `None` for ordinary or unknown input.
    pub async fn execute_command(
        &self,
        input: &str,
    ) -> Result<Option<CommandOutcome>, RuntimeError> {
        if parse_command(input).is_none() {
            return Ok(None);
        }
        // Resolve against one published generation, then pin it for the callback.
        // Commands can invoke session/model/UI capabilities which acquire this
        // same lock. Holding it across user code makes those operations fail or
        // deadlock, including a renderer command that appends a custom message.
        let runtime = {
            let _reload_guard = self.reload_lock.lock().await;
            self.agent.runtime()
        };
        self.execute_command_in_generation(input, runtime, None)
            .await
    }

    /// Dispatches an extension command before input hooks and resource expansion.
    pub async fn execute_extension_command(
        &self,
        input: &str,
    ) -> Result<Option<CommandOutcome>, RuntimeError> {
        if parse_command(input).is_none() {
            return Ok(None);
        }
        let runtime = {
            let _reload_guard = self.reload_lock.lock().await;
            self.agent.runtime()
        };
        self.execute_command_in_generation(input, runtime, Some(CommandSource::Extension))
            .await
    }

    /// Dispatches an extension command against the immutable generation pinned by an active submission.
    pub async fn execute_live_extension_command(
        &self,
        input: &str,
    ) -> Result<Option<CommandOutcome>, RuntimeError> {
        self.execute_command_in_generation(
            input,
            self.agent.runtime(),
            Some(CommandSource::Extension),
        )
        .await
    }

    async fn execute_command_in_generation(
        &self,
        input: &str,
        runtime: Arc<AgentRuntime>,
        source: Option<CommandSource>,
    ) -> Result<Option<CommandOutcome>, RuntimeError> {
        let Some((name, arguments)) = parse_command(input) else {
            return Ok(None);
        };
        let Some(command) = runtime.registries().command(name) else {
            return Ok(None);
        };
        if source.is_some_and(|source| {
            command
                .metadata()
                .map_or(CommandSource::Extension, |metadata| metadata.source)
                != source
        }) {
            return Ok(None);
        }
        let (_, signal) = AbortHandle::new();
        let context = CommandContext::with_plugin_context(
            self.cwd().to_path_buf(),
            signal,
            runtime.plugins().command_context_parts(),
        );
        let args = arguments.to_string();
        pi_plugin::catch_async_unwind(|| command.execute(context, args))
            .await
            .map_err(|panic_msg| RuntimeError::Command {
                command: name.to_string(),
                message: format!("command panicked: {panic_msg}"),
            })?
            .map(Some)
            .map_err(|error| RuntimeError::Command {
                command: name.to_string(),
                message: error.to_string(),
            })
    }

    async fn expand_input_resources(
        &self,
        runtime: &Arc<AgentRuntime>,
        mut text: String,
    ) -> Result<CommandOutcome, RuntimeError> {
        for source in [CommandSource::Skill, CommandSource::Prompt] {
            match self
                .execute_command_in_generation(&text, Arc::clone(runtime), Some(source))
                .await?
            {
                Some(CommandOutcome::Handled) => return Ok(CommandOutcome::Handled),
                Some(CommandOutcome::TransformInput(transformed)) => text = transformed,
                None => {}
            }
        }
        Ok(CommandOutcome::TransformInput(text))
    }

    pub fn active_tools(&self) -> Vec<String> {
        self.agent.state().active_tools
    }

    /// Prepares all selection and dynamic-prompt changes without modifying
    /// live state, then reserves the generation and Agent for an infallible commit.
    pub fn prepare_configuration(
        &self,
        patch: RuntimeConfigurationPatch,
    ) -> Result<PreparedRuntimeConfiguration<'_>, RuntimeError> {
        let reload_guard = self
            .reload_lock
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let generation = self.current_generation();
        let runtime = self.agent.runtime();
        let registries = runtime.registries();
        if let Some(model) = &patch.model
            && registries.provider(&model.provider).is_none()
        {
            return Err(RuntimeError::Provider(format!(
                "provider not found: {}",
                model.provider
            )));
        }
        let mut prompt_options = None;
        let mut system_prompt = None;
        let active_tools = if let Some(tools) = patch.active_tools {
            let mut unique = std::collections::HashSet::new();
            let tools = tools
                .into_iter()
                .filter(|tool| unique.insert(tool.clone()))
                .collect::<Vec<_>>();
            let unknown = tools
                .iter()
                .filter(|tool| registries.tool(tool).is_none())
                .cloned()
                .collect::<Vec<_>>();
            if !unknown.is_empty() {
                return Err(RuntimeError::UnknownTools(unknown.join(", ")));
            }
            let output = generation
                .prompt
                .as_ref()
                .map(|prompt| assemble_prompt(prompt, &tools, &self.workspace, registries))
                .transpose()?;
            prompt_options = Some(output.as_ref().and_then(|output| output.options.clone()));
            system_prompt = output.map(|output| output.system_prompt);
            Some(tools)
        } else {
            None
        };
        let (provider_id, model_id) = patch
            .model
            .map(|model| (Some(model.provider), Some(model.model_id)))
            .unwrap_or_default();
        let agent = self
            .agent
            .prepare_configuration(AgentConfigurationPatch {
                system_prompt,
                active_tools,
                provider_id,
                model_id,
                thinking_level: patch.thinking_level,
                ..AgentConfigurationPatch::default()
            })
            .map_err(|error| RuntimeError::Agent(error.to_string()))?;
        Ok(PreparedRuntimeConfiguration {
            _reload_guard: Some(reload_guard),
            agent: PreparedConfigurationAgent::Idle(agent),
            generation,
            prompt_options,
        })
    }

    /// Prepares only model and thinking selection during either idle or active runs.
    /// The Agent state lease keeps validation and synchronous persistence atomic with generation publication.
    pub fn prepare_model_configuration(
        &self,
        model: Option<ModelSelection>,
        thinking_level: Option<ThinkingLevel>,
    ) -> Result<PreparedRuntimeConfiguration<'_>, RuntimeError> {
        let agent = self
            .agent
            .prepare_model_configuration(model, thinking_level)
            .map_err(|error| RuntimeError::Agent(error.to_string()))?;
        Ok(PreparedRuntimeConfiguration {
            _reload_guard: None,
            agent: PreparedConfigurationAgent::Model(agent),
            generation: self.current_generation(),
            prompt_options: None,
        })
    }

    /// Atomically updates active tools and a dynamic base prompt.
    pub fn set_active_tools(
        &self,
        tools: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<(), RuntimeError> {
        self.prepare_configuration(RuntimeConfigurationPatch {
            active_tools: Some(tools.into_iter().map(Into::into).collect()),
            ..RuntimeConfigurationPatch::default()
        })?
        .commit();
        Ok(())
    }

    pub fn set_model(
        &self,
        provider_id: ProviderId,
        model_id: ModelId,
    ) -> Result<(), RuntimeError> {
        self.prepare_configuration(RuntimeConfigurationPatch {
            model: Some(ModelSelection {
                provider: provider_id,
                model_id,
            }),
            ..RuntimeConfigurationPatch::default()
        })?
        .commit();
        Ok(())
    }

    pub fn set_thinking_level(&self, thinking_level: ThinkingLevel) -> Result<(), RuntimeError> {
        self.prepare_configuration(RuntimeConfigurationPatch {
            thinking_level: Some(thinking_level),
            ..RuntimeConfigurationPatch::default()
        })?
        .commit();
        Ok(())
    }

    /// Restores persisted transcript and configuration into the current
    /// generation. The caller supplies the runtime; plugin instances and
    /// resource discovery are intentionally rebuilt outside the session file.
    pub fn restore_state(&self, restored: RuntimeRestoreState) -> Result<(), RuntimeError> {
        let _reload_guard = self
            .reload_lock
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let runtime = self.agent.runtime();
        let registries = runtime.registries();
        if registries.has_providers() && registries.provider(&restored.provider_id).is_none() {
            return Err(RuntimeError::Provider(format!(
                "provider not found: {}",
                restored.provider_id
            )));
        }
        let generation = self.current_generation();
        let mut stored_prompt = generation
            .prompt_options
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Prepared inputs and workspace are fixed for this generation. Restoring transcript
        // or model state with the same selected tools reuses the already-validated prompt.
        let output = if self.active_tools() == restored.active_tools {
            None
        } else {
            generation
                .prompt
                .as_ref()
                .map(|prompt| {
                    assemble_prompt(prompt, &restored.active_tools, &self.workspace, registries)
                })
                .transpose()?
        };
        let prompt_changed = output.is_some();
        let (system_prompt, prompt_options) = match output {
            Some(output) => (Some(output.system_prompt), output.options),
            None => (None, None),
        };
        self.agent
            .restore(AgentRestoreState {
                system_prompt,
                provider_id: restored.provider_id,
                model_id: restored.model_id,
                thinking_level: restored.thinking_level,
                active_tools: restored.active_tools,
                messages: restored.messages,
            })
            .map_err(|error| RuntimeError::Agent(error.to_string()))?;
        if prompt_changed {
            *stored_prompt = prompt_options;
        }
        Ok(())
    }

    pub async fn prompt(
        &self,
        input: impl Into<PromptInput>,
    ) -> Result<AgentLoopOutcome, RuntimeError> {
        let _reload_guard = self.reload_lock.lock().await;
        self.prompt_locked(input.into()).await
    }

    /// Runs command dispatch, input hooks, and the agent under one generation
    /// lease so a reload cannot split a single text submission across two
    /// generations.
    pub async fn submit_text(
        &self,
        text: impl Into<String>,
    ) -> Result<TextSubmissionOutcome, RuntimeError> {
        match self.prepare_text_submission(text).await? {
            PreparedTextSubmission::Handled => Ok(TextSubmissionOutcome::Handled),
            PreparedTextSubmission::Agent(prepared) => prepared
                .run()
                .await
                .map(Box::new)
                .map(TextSubmissionOutcome::Agent),
        }
    }

    /// Preprocesses a text submission while retaining the generation lease.
    /// Session orchestration uses the gap before [`PreparedRuntimePrompt::run`]
    /// to durably record an operation and provision its initial user message.
    pub async fn prepare_text_submission(
        &self,
        text: impl Into<String>,
    ) -> Result<PreparedTextSubmission, RuntimeError> {
        let reload_guard = Arc::clone(&self.reload_lock).lock_owned().await;
        let mut text = text.into();
        let display_text = text.clone();
        let runtime = self.agent.runtime();
        if let Some(outcome) = self
            .execute_command_in_generation(
                &text,
                Arc::clone(&runtime),
                Some(CommandSource::Extension),
            )
            .await?
        {
            match outcome {
                CommandOutcome::Handled => return Ok(PreparedTextSubmission::Handled),
                CommandOutcome::TransformInput(transformed) => text = transformed,
            }
        }
        self.prepare_submission_locked(
            reload_guard,
            runtime,
            display_text,
            text,
            None,
            InputSource::Interactive,
        )
        .await
    }

    /// Runs input hooks after a host has already dispatched a slash command.
    ///
    /// Session hosts use this split so a command may replace the current
    /// session without waiting on the old session's operation gate. The
    /// returned prompt still retains one generation lease across input hooks
    /// and the eventual agent run.
    pub async fn prepare_submission_after_command(
        &self,
        display_text: String,
        text: String,
        images: Option<Vec<ImageContent>>,
    ) -> Result<PreparedTextSubmission, RuntimeError> {
        self.prepare_submission_after_command_with_source(
            display_text,
            text,
            images,
            InputSource::Interactive,
        )
        .await
    }

    /// Prepares input with the submitting frontend's identity after command dispatch.
    pub async fn prepare_submission_after_command_with_source(
        &self,
        display_text: String,
        text: String,
        images: Option<Vec<ImageContent>>,
        source: InputSource,
    ) -> Result<PreparedTextSubmission, RuntimeError> {
        let reload_guard = Arc::clone(&self.reload_lock).lock_owned().await;
        let runtime = self.agent.runtime();
        self.prepare_submission_locked(reload_guard, runtime, display_text, text, images, source)
            .await
    }

    /// Pins the current generation for an already-structured message batch.
    /// Structured callers deliberately bypass slash-command and input-hook
    /// preprocessing, matching [`Self::prompt`].
    pub async fn prepare_message_submission(
        &self,
        messages: Vec<Message>,
    ) -> PreparedRuntimeMessages {
        let reload_guard = Arc::clone(&self.reload_lock).lock_owned().await;
        let runtime = self.agent.runtime();
        PreparedRuntimeMessages {
            runtime: self.clone(),
            _reload_guard: reload_guard,
            generation: runtime.generation(),
            messages,
        }
    }

    async fn prepare_submission_locked(
        &self,
        reload_guard: tokio::sync::OwnedMutexGuard<()>,
        runtime: Arc<AgentRuntime>,
        display_text: String,
        mut text: String,
        input_images: Option<Vec<ImageContent>>,
        source: InputSource,
    ) -> Result<PreparedTextSubmission, RuntimeError> {
        let mut images = input_images.clone().unwrap_or_default();
        match self
            .process_input_locked(&runtime, &text, input_images, source, None)
            .await?
        {
            InputPatch::Handled => return Ok(PreparedTextSubmission::Handled),
            InputPatch::Transform {
                text: transformed,
                images: transformed_images,
            } => {
                text = transformed;
                images = transformed_images.unwrap_or_default();
            }
            InputPatch::Continue => {}
        }
        match self.expand_input_resources(&runtime, text).await? {
            CommandOutcome::Handled => return Ok(PreparedTextSubmission::Handled),
            CommandOutcome::TransformInput(transformed) => text = transformed,
        }
        Ok(PreparedTextSubmission::Agent(PreparedRuntimePrompt {
            runtime: self.clone(),
            _reload_guard: reload_guard,
            generation: runtime.generation(),
            display_text,
            text,
            images,
            timestamp_ms: now_ms(),
        }))
    }

    /// Runs command dispatch and input hooks against the generation currently
    /// owned by an active agent run. This deliberately does not acquire the
    /// reload mutex: the active prepared submission already holds that lease.
    pub async fn process_queued_input(
        &self,
        text: impl Into<String>,
        input_images: Option<Vec<ImageContent>>,
        streaming_behavior: InputStreamingBehavior,
    ) -> Result<QueuedTextOutcome, RuntimeError> {
        self.process_queued_input_with_source(
            text,
            input_images,
            InputSource::Interactive,
            Some(streaming_behavior),
        )
        .await
    }

    /// Preprocesses concurrent input without reacquiring the active generation lease.
    pub async fn process_queued_input_with_source(
        &self,
        text: impl Into<String>,
        input_images: Option<Vec<ImageContent>>,
        source: InputSource,
        streaming_behavior: Option<InputStreamingBehavior>,
    ) -> Result<QueuedTextOutcome, RuntimeError> {
        let mut text = text.into();
        let display_text = text.clone();
        let runtime = self.agent.runtime();
        if let Some(outcome) = self
            .execute_command_in_generation(&text, runtime, Some(CommandSource::Extension))
            .await?
        {
            match outcome {
                CommandOutcome::Handled => return Ok(QueuedTextOutcome::Handled),
                CommandOutcome::TransformInput(transformed) => text = transformed,
            }
        }
        self.process_queued_input_after_command(
            display_text,
            text,
            input_images,
            source,
            streaming_behavior,
        )
        .await
    }

    /// Runs concurrent input hooks after the session has dispatched a command.
    pub async fn process_queued_input_after_command(
        &self,
        display_text: String,
        mut text: String,
        input_images: Option<Vec<ImageContent>>,
        source: InputSource,
        streaming_behavior: Option<InputStreamingBehavior>,
    ) -> Result<QueuedTextOutcome, RuntimeError> {
        let runtime = self.agent.runtime();
        let mut images = input_images.clone().unwrap_or_default();
        match self
            .process_input_locked(&runtime, &text, input_images, source, streaming_behavior)
            .await?
        {
            InputPatch::Handled => return Ok(QueuedTextOutcome::Handled),
            InputPatch::Transform {
                text: transformed,
                images: transformed_images,
            } => {
                text = transformed;
                images = transformed_images.unwrap_or_default();
            }
            InputPatch::Continue => {}
        }
        match self.expand_input_resources(&runtime, text).await? {
            CommandOutcome::Handled => return Ok(QueuedTextOutcome::Handled),
            CommandOutcome::TransformInput(transformed) => text = transformed,
        }
        Ok(QueuedTextOutcome::Message {
            generation: runtime.generation(),
            display_text,
            text,
            images,
        })
    }

    /// Continues from the restored transcript. This is used after overflow
    /// compaction and transient provider failures.
    pub async fn continue_run(&self) -> Result<AgentLoopOutcome, RuntimeError> {
        let _reload_guard = self.reload_lock.lock().await;
        self.refresh_discovery_prompt()?;
        let before = self.active_tools();
        let result = self
            .agent
            .continue_run()
            .await
            .map_err(|error| RuntimeError::Agent(error.to_string()));
        self.finish_discovery(before, result)
    }

    /// Resume a session's current activity without repeating input preparation hooks.
    pub async fn continue_activity(&self) -> Result<AgentLoopOutcome, RuntimeError> {
        let _reload_guard = self.reload_lock.lock().await;
        self.refresh_discovery_prompt()?;
        let before = self.active_tools();
        let result = self
            .agent
            .continue_activity()
            .await
            .map_err(|error| RuntimeError::Agent(error.to_string()));
        self.finish_discovery(before, result)
    }

    /// Runs an isolated, tool-free provider completion without mutating the
    /// agent transcript or emitting agent lifecycle events.
    pub async fn complete(
        &self,
        request: RuntimeCompletionRequest,
        signal: AbortSignal,
    ) -> Result<AssistantMessage, RuntimeError> {
        self.complete_with_retry(
            request,
            signal,
            self.blueprint.completion_retry_policy,
            |_| {},
        )
        .await
    }

    /// Runs an isolated completion with caller-owned retry policy and progress reporting.
    pub async fn complete_with_retry(
        &self,
        request: RuntimeCompletionRequest,
        signal: AbortSignal,
        policy: Option<CompletionRetryPolicy>,
        observer: impl Fn(CompletionRetryEvent) + Send + Sync,
    ) -> Result<AssistantMessage, RuntimeError> {
        // Hooks may await this while the parent prompt owns reload_lock.
        // Pin the immutable generation instead of re-entering that lock, and
        // keep provider/model selection stable across completion retries.
        let generation = self.current_generation();
        let selection = request.model.clone().unwrap_or_else(|| {
            let state = self.agent.state();
            ModelSelection {
                provider: state.provider_id,
                model_id: state.model_id,
            }
        });
        let mut retry_attempt = 0_u32;
        let result = loop {
            let result = Self::complete_once(
                &generation.agent,
                self.cwd(),
                request
                    .routing_session_id
                    .clone()
                    .or_else(|| self.agent.session_id()),
                &selection,
                &request,
                signal.clone(),
            )
            .await;
            let Some(policy) = policy else {
                break result;
            };
            if !policy.enabled
                || retry_attempt >= policy.max_retries
                || !completion_result_is_retryable(&result)
            {
                break result;
            }
            retry_attempt = retry_attempt.saturating_add(1);
            let multiplier = 1_u64
                .checked_shl(retry_attempt.saturating_sub(1))
                .unwrap_or(u64::MAX);
            let delay_ms = policy.base_delay_ms.saturating_mul(multiplier);
            let error_message = match &result {
                Ok(message) => message
                    .error_message
                    .clone()
                    .unwrap_or_else(|| "Unknown error".into()),
                Err(error) => error.to_string(),
            };
            observer(CompletionRetryEvent::Scheduled {
                attempt: retry_attempt,
                max_attempts: policy.max_retries,
                delay_ms,
                error_message,
            });
            tokio::select! {
                () = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => {}
                () = signal.wait() => break Err(RuntimeError::Aborted),
            }
            observer(CompletionRetryEvent::AttemptStart);
        };
        if retry_attempt > 0 {
            observer(CompletionRetryEvent::Finished);
        }
        result
    }

    async fn complete_once(
        runtime: &AgentRuntime,
        cwd: &std::path::Path,
        session_id: Option<String>,
        selection: &ModelSelection,
        request: &RuntimeCompletionRequest,
        signal: AbortSignal,
    ) -> Result<AssistantMessage, RuntimeError> {
        let provider = runtime
            .registries()
            .provider(&selection.provider)
            .ok_or_else(|| {
                RuntimeError::Provider(format!("provider not found: {}", selection.provider))
            })?;
        let call_context = ProviderCallContext::new(
            runtime.generation(),
            cwd.to_path_buf(),
            selection.provider.clone(),
            selection.model_id.clone(),
            Arc::clone(runtime.provider_plugins()),
        );
        let model_spec = runtime
            .registries()
            .model(&selection.provider, &selection.model_id)
            .cloned();
        let model_cost = model_spec.as_ref().map(|model| model.cost.clone());
        let mut stream = provider
            .stream(
                ProviderRequest {
                    model_spec: model_spec.clone(),
                    model: selection.model_id.clone(),
                    system_prompt: request.system_prompt.clone(),
                    messages: request.messages.clone(),
                    tools: Vec::new(),
                    thinking_level: request.thinking_level,
                    thinking_budgets: request.thinking_budgets,
                    max_output_tokens: request.max_output_tokens,
                    cache_retention: request.cache_retention,
                    headers: Default::default(),
                    sampling_params: Default::default(),
                    session_id,
                },
                call_context,
                signal.child(),
            )
            .await
            .map_err(|error| RuntimeError::Provider(error.to_string()))?;
        let mut assembler = StreamAssembler::new();
        loop {
            let item = tokio::select! {
                biased;
                () = signal.wait() => return Err(RuntimeError::Aborted),
                item = stream.next() => item,
            };
            let Some(item) = item else {
                break;
            };
            let mut event = item.map_err(|error| RuntimeError::Provider(error.to_string()))?;
            if let (Some(cost), StreamEvent::Done { usage, .. }) = (&model_cost, &mut event) {
                usage.cost = cost.calculate(usage);
            }
            assembler
                .push(event)
                .map_err(|error| RuntimeError::Assembly(error.to_string()))?;
        }
        assembler
            .finish()
            .map_err(|error| RuntimeError::Assembly(error.to_string()))
    }

    /// Rebuilds every factory-backed plugin and all derived registries and
    /// prompt state. The current generation is retained if preparation or
    /// compatibility validation fails.
    pub async fn reload(&self) -> Result<ReloadReport, RuntimeError> {
        let _reload_guard = self.reload_lock.lock().await;
        let previous = self.agent.runtime();
        let next_id = previous.generation().saturating_add(1);
        let state = self.agent.state();
        let (next, _) = build_generation(
            &self.blueprint,
            next_id,
            ToolSelection::Explicit(state.active_tools.clone()),
        )?;
        let next = Arc::new(next);
        if previous.registries().provider(&state.provider_id).is_some()
            && next
                .agent
                .registries()
                .provider(&state.provider_id)
                .is_none()
        {
            return Err(RuntimeError::Provider(format!(
                "reload would remove the active provider: {}",
                state.provider_id
            )));
        }
        let published = Arc::clone(&next);
        let generation_slot = Arc::clone(&self.generation);
        self.agent
            .replace_runtime_transaction(Arc::clone(&next.agent), move || {
                *generation_slot
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = published;
            })
            .await
            .map_err(|error| RuntimeError::Agent(error.to_string()))?;
        Ok(ReloadReport {
            previous_generation: previous.generation(),
            generation: next_id,
            plugin_order: next.agent.plugins().plugin_order(),
            provider_plugin_order: next.agent.provider_plugins().plugin_order(),
            resource_diagnostics: next.resource_diagnostics.clone(),
        })
    }

    pub fn abort(&self) {
        self.agent.abort();
    }

    pub async fn wait_for_idle(&self) {
        self.agent.wait_for_idle().await;
    }

    /// Dispatches the product-level lifecycle event after session-owned retry,
    /// compaction, and queued continuation orchestration has fully settled.
    pub async fn dispatch_agent_settled(&self, aborted: bool) {
        let runtime = self.agent.runtime();
        let (_, signal) = AbortHandle::new();
        runtime
            .plugins()
            .agent_settled(
                &RunId::next(),
                self.cwd(),
                &signal,
                AgentSettledEvent { aborted },
            )
            .await;
    }

    fn current_generation(&self) -> Arc<RuntimeGeneration> {
        // The two reads form a small seqlock around the sidecar. A reader
        // racing reload retries instead of returning a mixed generation.
        loop {
            let before = self.agent.runtime().generation();
            let generation = Arc::clone(
                &self
                    .generation
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            let after = self.agent.runtime().generation();
            if before == after && after == generation.agent.generation() {
                return generation;
            }
            std::hint::spin_loop();
        }
    }

    async fn process_input_locked(
        &self,
        runtime: &AgentRuntime,
        text: &str,
        images: Option<Vec<ImageContent>>,
        source: InputSource,
        streaming_behavior: Option<InputStreamingBehavior>,
    ) -> Result<InputPatch, RuntimeError> {
        let (_, signal) = AbortHandle::new();
        runtime
            .plugins()
            .input(
                self.cwd(),
                &signal,
                InputEvent {
                    text: text.to_string(),
                    images,
                    source,
                    streaming_behavior,
                },
            )
            .await
            .map_err(|error| RuntimeError::Input(error.to_string()))
    }

    async fn prompt_locked(&self, input: PromptInput) -> Result<AgentLoopOutcome, RuntimeError> {
        self.refresh_discovery_prompt()?;
        let before = self.active_tools();
        let result = self
            .agent
            .prompt(input)
            .await
            .map_err(|error| RuntimeError::Agent(error.to_string()));
        self.finish_discovery(before, result)
    }

    fn finish_discovery(
        &self,
        before: Vec<String>,
        result: Result<AgentLoopOutcome, RuntimeError>,
    ) -> Result<AgentLoopOutcome, RuntimeError> {
        if before != self.active_tools() {
            self.current_generation()
                .discovery_prompt_dirty
                .store(true, std::sync::atomic::Ordering::Release);
            self.refresh_discovery_prompt()?;
        }
        result
    }

    /// A discovery changes declarations during the loop. Refresh the reusable
    /// base only once that run has ended, preserving its hook-derived prompt.
    /// A failed renderer remains dirty and is retried before any later run.
    fn refresh_discovery_prompt(&self) -> Result<(), RuntimeError> {
        let generation = self.current_generation();
        if !generation
            .discovery_prompt_dirty
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(());
        }
        if let Some(prompt) = &generation.prompt {
            let active_tools = self.active_tools();
            let output = assemble_prompt(
                prompt,
                &active_tools,
                &self.workspace,
                generation.agent.registries(),
            )?;
            self.agent
                .prepare_configuration(AgentConfigurationPatch {
                    system_prompt: Some(output.system_prompt),
                    ..AgentConfigurationPatch::default()
                })
                .map_err(|error| RuntimeError::Agent(error.to_string()))?
                .commit_preserving_activity_prompt();
            *generation
                .prompt_options
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = output.options;
        }
        generation
            .discovery_prompt_dirty
            .store(false, std::sync::atomic::Ordering::Release);
        Ok(())
    }
}

fn input_user_message(text: String, images: Vec<ImageContent>, timestamp_ms: i64) -> UserMessage {
    let mut content = vec![ContentBlock::Text(TextContent::new(text))];
    content.extend(images.into_iter().map(ContentBlock::Image));
    UserMessage {
        content,
        timestamp_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn allowed_tool_scope_survives_deselection_and_reload_without_widening() {
        let runtime = PiRuntime::builder()
            .provider_plugin(ScriptedProviderPlugin::scripted([]))
            .plugin_factory(TestToolsPlugin::new)
            .allowed_tools(vec!["echo".into()])
            .allowed_tools(vec!["echo".into(), "delay".into()])
            .agent_options(AgentOptions {
                active_tools: vec!["echo".into(), "delay".into()],
                ..AgentOptions::default()
            })
            .build()
            .unwrap();
        assert_eq!(runtime.active_tools(), ["echo"]);
        assert_eq!(
            runtime
                .tool_specs()
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["echo"]
        );
        assert!(runtime.set_active_tools(["delay"]).is_err());
        runtime.set_active_tools(Vec::<String>::new()).unwrap();
        runtime.reload().await.unwrap();
        assert!(runtime.active_tools().is_empty());
        assert!(runtime.set_active_tools(["delay"]).is_err());
        runtime.set_active_tools(["echo"]).unwrap();
        assert_eq!(runtime.active_tools(), ["echo"]);
    }

    #[tokio::test]
    async fn prepared_configuration_pins_generation_and_prompt_until_commit() {
        let runtime = PiRuntime::builder()
            .provider_plugin(ScriptedProviderPlugin::scripted([ScriptedTurn::Text(
                "done".into(),
            )]))
            .plugin(TestToolsPlugin::new())
            .agent_options(AgentOptions {
                active_tools: vec!["echo".into()],
                ..AgentOptions::default()
            })
            .system_prompt(SystemPrompt::dynamic(|_: &WorkspaceSnapshot| {
                Ok(PreparedSystemPrompt::new(|context: PromptContext<'_>| {
                    let tools = context
                        .active_tools
                        .iter()
                        .map(|tool| tool.name.as_str())
                        .collect::<Vec<_>>();
                    Ok(PromptOutput {
                        system_prompt: tools.join(","),
                        options: Some(named_string_array("tools", &tools)),
                        ..Default::default()
                    })
                }))
            }))
            .build()
            .unwrap();
        let prepare = || {
            runtime
                .prepare_configuration(RuntimeConfigurationPatch {
                    active_tools: Some(vec!["delay".into(), "delay".into()]),
                    ..RuntimeConfigurationPatch::default()
                })
                .unwrap()
        };
        let prepared = prepare();
        assert_eq!(prepared.configuration().active_tools, ["delay"]);
        assert_eq!(runtime.active_tools(), ["echo"]);
        assert_eq!(runtime.agent().state().system_prompt, "echo");
        assert_eq!(
            json_member(&runtime.prompt_options().unwrap(), "tools")
                .get()
                .as_bytes(),
            br#"["echo"]"#
        );
        assert!(matches!(
            runtime.set_thinking_level(ThinkingLevel::High),
            Err(RuntimeError::Busy)
        ));
        assert!(
            runtime
                .agent()
                .configure(AgentConfigurationPatch::default())
                .is_err()
        );
        let mut reload = Box::pin(runtime.reload());
        assert!(futures::poll!(&mut reload).is_pending());
        drop(reload);
        drop(prepared);
        assert_eq!(runtime.active_tools(), ["echo"]);
        assert_eq!(runtime.agent().state().system_prompt, "echo");

        let prepared = prepare();
        let mut prompt = Box::pin(runtime.prompt("start after commit"));
        assert!(futures::poll!(&mut prompt).is_pending());
        prepared.commit();
        prompt.await.unwrap();
        assert_eq!(runtime.active_tools(), ["delay"]);
        assert_eq!(
            json_member(&runtime.prompt_options().unwrap(), "tools")
                .get()
                .as_bytes(),
            br#"["delay"]"#
        );
        runtime.reload().await.unwrap();
        assert_eq!(runtime.active_tools(), ["delay"]);
    }
    use pi_agent::{AgentEventListener, AgentOptions};
    use pi_core::{
        AgentEvent, ContentBlock, CustomMessage, CustomMessageContent, Message, PluginId,
        ResponseMetadata, StopReason, StreamEvent, TextContent, ToolCall, Usage, UserMessage,
    };
    use pi_plugin::{
        AgentEndEvent, AgentPluginContext, AgentStartEvent, BeforeAgentStartEvent,
        BeforeAgentStartPatch, BeforeProviderRequestEvent, Command, CommandError, ContextEvent,
        ContextPatch, InputContext, InputEvent, InputPatch, MessageEndEvent, MessageEndPatch,
        MessageStartEvent, MessageUpdateEvent, Plugin, PluginError, Provider, ProviderCallContext,
        ProviderError, ProviderPlugin, ProviderPluginContext, ProviderRegisterContext,
        ProviderStream, RegisterContext, ToolCallBlock, ToolCallEvent, ToolCallPatch,
        ToolExecutionEndEvent, ToolExecutionStartEvent, ToolExecutionUpdateEvent, ToolResultEvent,
        ToolResultPatch, TurnEndEvent, TurnStartEvent,
    };
    use pi_test_support::{
        RawValueExt, ScriptedProviderPlugin, ScriptedTurn, TestToolsPlugin, raw_json,
        raw_json_member, raw_json_value,
    };
    use serde_json::value::RawValue;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::Notify;

    fn provider_payload(model: &ModelId, messages: usize) -> Arc<RawValue> {
        raw_json_value(&serde_json::json!({
            "model": model.as_str(),
            "messages": messages,
        }))
    }

    fn with_hook_generation(
        payload: &Arc<RawValue>,
        generation: u64,
    ) -> Result<Arc<RawValue>, PluginError> {
        let mut payload: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(payload.get())
                .map_err(|error| PluginError::Failure(error.to_string()))?;
        payload.insert("hook_generation".into(), generation.into());
        Ok(raw_json_value(&payload))
    }

    fn json_member(document: &Arc<RawValue>, expected: &str) -> Arc<RawValue> {
        raw_json_member(document, expected)
            .unwrap()
            .unwrap_or_else(|| panic!("missing {expected}"))
    }

    fn json_string_member(document: &Arc<RawValue>, expected: &str) -> String {
        let value = json_member(document, expected);
        serde_json::from_str(value.get()).unwrap()
    }

    fn named_string_array(name: &str, values: &[impl AsRef<str>]) -> Arc<RawValue> {
        let values = values
            .iter()
            .map(|value| serde_json::Value::String(value.as_ref().to_owned()))
            .collect();
        raw_json_value(&serde_json::Value::Object(
            [(name.to_owned(), serde_json::Value::Array(values))]
                .into_iter()
                .collect(),
        ))
    }

    fn domain_prompt_options(
        revision: usize,
        names: &[String],
        cwd: &std::path::Path,
    ) -> Arc<RawValue> {
        raw_json_value(&serde_json::json!({
            "revision": revision,
            "selectedTools": names,
            "cwd": cwd.to_string_lossy(),
        }))
    }

    fn revision_options(revision: usize) -> Arc<RawValue> {
        raw_json_value(&serde_json::json!({ "revision": revision }))
    }

    fn option_wire_eq(left: Option<&Arc<RawValue>>, right: Option<&Arc<RawValue>>) -> bool {
        match (left, right) {
            (Some(left), Some(right)) => left.wire_eq(right),
            (None, None) => true,
            _ => false,
        }
    }

    struct DuplicatePlugin;

    #[pi_plugin::plugin]
    impl Plugin for DuplicatePlugin {
        fn id(&self) -> PluginId {
            PluginId::new("duplicate")
        }
    }

    struct IdOnlyPlugin(&'static str);

    #[pi_plugin::plugin]
    impl Plugin for IdOnlyPlugin {
        fn id(&self) -> PluginId {
            PluginId::new(self.0)
        }
    }

    #[test]
    fn pinned_and_factory_sources_preserve_builder_order() {
        let runtime = PiRuntime::builder()
            .plugin(IdOnlyPlugin("first"))
            .plugin_factory(|| IdOnlyPlugin("second"))
            .plugin(IdOnlyPlugin("third"))
            .build()
            .unwrap();

        assert_eq!(
            runtime.plugin_order(),
            vec![
                PluginId::new("first"),
                PluginId::new("second"),
                PluginId::new("third"),
            ]
        );
    }

    #[test]
    fn duplicate_plugin_ids_fail_runtime_construction() {
        let error = match PiRuntime::builder()
            .plugin(DuplicatePlugin)
            .plugin(DuplicatePlugin)
            .build()
        {
            Ok(_) => panic!("duplicate plugin IDs must fail"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("duplicate plugin id"));
    }

    #[test]
    fn duplicate_provider_plugin_ids_fail_runtime_construction() {
        let error = match PiRuntime::builder()
            .provider_plugin(ScriptedProviderPlugin::scripted([]))
            .provider_plugin(ScriptedProviderPlugin::scripted([]))
            .build()
        {
            Ok(_) => panic!("duplicate provider plugin IDs must fail"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("duplicate provider plugin id"));
    }

    #[tokio::test]
    async fn reload_rebuilds_factory_backed_provider_plugins() {
        let builds = Arc::new(AtomicUsize::new(0));
        let builds_for_factory = Arc::clone(&builds);
        let runtime = PiRuntime::builder()
            .provider_plugin_factory(move || {
                builds_for_factory.fetch_add(1, Ordering::SeqCst);
                ScriptedProviderPlugin::scripted([])
            })
            .build()
            .unwrap();

        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert_eq!(
            runtime.provider_plugin_order(),
            vec![PluginId::new("scripted-provider")]
        );
        let report = runtime.reload().await.unwrap();
        assert_eq!(builds.load(Ordering::SeqCst), 2);
        assert_eq!(
            report.provider_plugin_order,
            vec![PluginId::new("scripted-provider")]
        );
    }

    struct GenerationCatalogPlugin {
        name: String,
    }

    struct HookedProvider {
        payloads: Arc<Mutex<Vec<Arc<RawValue>>>>,
    }

    #[async_trait::async_trait]
    impl Provider for HookedProvider {
        fn id(&self) -> ProviderId {
            ProviderId::new("hooked")
        }

        async fn stream(
            &self,
            request: ProviderRequest,
            context: ProviderCallContext,
            signal: AbortSignal,
        ) -> Result<ProviderStream, ProviderError> {
            let payload = context
                .before_provider_request(
                    &signal,
                    provider_payload(&request.model, request.messages.len()),
                )
                .await?;
            self.payloads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(payload);
            Ok(Box::pin(futures::stream::iter([
                Ok(StreamEvent::Start {
                    metadata: ResponseMetadata::new(
                        ProviderId::new("hooked"),
                        request.model,
                        "fixture",
                        0,
                    ),
                }),
                Ok(StreamEvent::TextStart { content_index: 0 }),
                Ok(StreamEvent::TextDelta {
                    content_index: 0,
                    delta: "ok".to_string(),
                }),
                Ok(StreamEvent::TextEnd {
                    content_index: 0,
                    text_signature: None,
                }),
                Ok(StreamEvent::Done {
                    reason: StopReason::Stop,
                    usage: Usage::default(),
                }),
            ])))
        }
    }

    struct HookedProviderPlugin {
        provider: Arc<HookedProvider>,
    }

    #[pi_plugin::provider_plugin]
    impl ProviderPlugin for HookedProviderPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("hook-fixture")
        }

        fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
            context.register_provider(self.provider.clone())
        }

        async fn before_provider_request(
            &self,
            context: ProviderPluginContext,
            event: BeforeProviderRequestEvent,
        ) -> std::result::Result<Option<Arc<RawValue>>, PluginError> {
            Ok(Some(with_hook_generation(
                &event.payload,
                context.generation(),
            )?))
        }
    }

    #[pi_plugin::provider_plugin]
    impl ProviderPlugin for GenerationCatalogPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("generation-models")
        }

        fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
            context.register_model(ModelSpec::new(
                "scripted",
                "test",
                self.name.clone(),
                "scripted",
            ))
        }
    }

    #[tokio::test]
    async fn reload_rebuilds_model_catalog_provider_plugins_in_the_same_generation() {
        let builds = Arc::new(AtomicUsize::new(0));
        let builds_for_factory = Arc::clone(&builds);
        let runtime = PiRuntime::builder()
            .provider_plugin(ScriptedProviderPlugin::scripted([]))
            .provider_plugin_factory(move || GenerationCatalogPlugin {
                name: format!(
                    "generation-{}",
                    builds_for_factory.fetch_add(1, Ordering::SeqCst) + 1
                ),
            })
            .build()
            .unwrap();

        assert_eq!(runtime.models()[0].name, "generation-1");
        let report = runtime.reload().await.unwrap();
        assert_eq!(runtime.models()[0].name, "generation-2");
        assert_eq!(
            report.provider_plugin_order,
            vec![
                PluginId::new("scripted-provider"),
                PluginId::new("generation-models")
            ]
        );
    }

    #[tokio::test]
    async fn provider_plugin_request_hook_runs_through_the_agent_generation() {
        let payloads = Arc::new(Mutex::new(Vec::new()));
        let runtime = PiRuntime::builder()
            .provider_plugin(HookedProviderPlugin {
                provider: Arc::new(HookedProvider {
                    payloads: Arc::clone(&payloads),
                }),
            })
            .agent_options(AgentOptions {
                provider_id: ProviderId::new("hooked"),
                model_id: ModelId::new("model"),
                ..AgentOptions::default()
            })
            .build()
            .unwrap();

        runtime.prompt("hello").await.unwrap();

        let payloads = payloads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(payloads.len(), 1);
        assert_eq!(
            json_member(&payloads[0], "model").get().as_bytes(),
            br#""model""#
        );
        assert_eq!(json_member(&payloads[0], "messages").get().as_bytes(), b"1");
        assert_eq!(
            json_member(&payloads[0], "hook_generation")
                .get()
                .as_bytes(),
            b"1"
        );
    }

    struct GenerationPlugin {
        value: usize,
        duplicate_command: bool,
    }

    #[pi_plugin::plugin]
    impl Plugin for GenerationPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("generation")
        }

        fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
            context.register_command(Arc::new(GenerationCommand(self.value)))?;
            if self.duplicate_command {
                context.register_command(Arc::new(GenerationCommand(self.value)))?;
            }
            Ok(())
        }
    }

    struct GenerationCommand(usize);

    #[async_trait::async_trait]
    impl Command for GenerationCommand {
        fn spec(&self) -> CommandSpec {
            CommandSpec {
                name: "generation".to_string(),
                description: "Returns the runtime generation fixture".to_string(),
                argument_hint: None,
            }
        }

        async fn execute(
            &self,
            _context: CommandContext,
            _arguments: String,
        ) -> Result<CommandOutcome, CommandError> {
            Ok(CommandOutcome::TransformInput(self.0.to_string()))
        }
    }

    async fn generation_command(runtime: &PiRuntime) -> String {
        let Some(CommandOutcome::TransformInput(value)) =
            runtime.execute_command("/generation").await.unwrap()
        else {
            panic!("expected generation command transformation")
        };
        value
    }

    struct SuffixInputPlugin;

    #[pi_plugin::plugin]
    impl Plugin for SuffixInputPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("suffix-input")
        }

        async fn input(
            &self,
            _context: InputContext,
            event: InputEvent,
        ) -> Result<InputPatch, PluginError> {
            Ok(InputPatch::Transform {
                text: format!("{}|input", event.text),
                images: None,
            })
        }
    }

    #[derive(Clone)]
    struct MultimodalInputPlugin {
        events: Arc<Mutex<Vec<InputEvent>>>,
    }

    #[pi_plugin::plugin]
    impl Plugin for MultimodalInputPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("multimodal-input")
        }

        async fn input(
            &self,
            _context: InputContext,
            event: InputEvent,
        ) -> Result<InputPatch, PluginError> {
            self.events.lock().unwrap().push(event.clone());
            Ok(if event.streaming_behavior.is_none() {
                InputPatch::Transform {
                    text: format!("{}|image", event.text),
                    images: Some(vec![ImageContent {
                        data: "aW1hZ2U=".to_string(),
                        mime_type: "image/png".to_string(),
                    }]),
                }
            } else {
                InputPatch::Continue
            })
        }
    }

    #[tokio::test]
    async fn prepared_input_keeps_its_timestamp_across_delayed_run_admission() {
        for images in [
            None,
            Some(vec![ImageContent {
                data: "aW1hZ2U=".into(),
                mime_type: "image/png".into(),
            }]),
        ] {
            let scripted = ScriptedProviderPlugin::scripted([ScriptedTurn::Text("done".into())]);
            let provider = scripted.provider();
            let runtime = PiRuntime::builder()
                .provider_plugin(scripted)
                .build()
                .unwrap();
            let PreparedTextSubmission::Agent(prepared) = runtime
                .prepare_submission_after_command("input".into(), "input".into(), images)
                .await
                .unwrap()
            else {
                panic!("expected prepared text")
            };
            let expected = prepared.user_message();
            tokio::time::sleep(std::time::Duration::from_millis(3)).await;
            assert!(now_ms() > expected.timestamp_ms);
            prepared.run().await.unwrap();
            assert_eq!(provider.requests()[0].messages[0], Message::User(expected));
        }
    }

    #[tokio::test]
    async fn input_hook_images_reach_the_provider_and_streaming_metadata_reaches_hooks() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let submitted_image = ImageContent {
            data: "c3VibWl0dGVk".to_string(),
            mime_type: "image/jpeg".to_string(),
        };
        let queued_image = ImageContent {
            data: "cXVldWVk".to_string(),
            mime_type: "image/webp".to_string(),
        };
        let scripted = ScriptedProviderPlugin::scripted([ScriptedTurn::Text("done".to_string())]);
        let provider = scripted.provider();
        let runtime = PiRuntime::builder()
            .plugin(MultimodalInputPlugin {
                events: Arc::clone(&events),
            })
            .provider_plugin(scripted)
            .build()
            .unwrap();

        let PreparedTextSubmission::Agent(prepared) = runtime
            .prepare_submission_after_command(
                "review".to_string(),
                "review".to_string(),
                Some(vec![submitted_image.clone()]),
            )
            .await
            .unwrap()
        else {
            panic!("expected an agent submission");
        };
        prepared.run().await.unwrap();
        let QueuedTextOutcome::Message { images, .. } = runtime
            .process_queued_input(
                "follow",
                Some(vec![queued_image.clone()]),
                InputStreamingBehavior::FollowUp,
            )
            .await
            .unwrap()
        else {
            panic!("expected a queued message");
        };

        assert!(
            matches!(&provider.requests()[0].messages[0], Message::User(user)
            if matches!(&user.content[..], [ContentBlock::Text(text), ContentBlock::Image(image)]
                if text.text == "review|image"
                    && image.data == "aW1hZ2U="
                    && image.mime_type == "image/png"))
        );
        assert_eq!(images, vec![queued_image.clone()]);
        let events = events.lock().unwrap();
        assert_eq!(events[0].source, InputSource::Interactive);
        assert_eq!(events[0].streaming_behavior, None);
        assert_eq!(events[0].images, Some(vec![submitted_image]));
        assert_eq!(events[1].source, InputSource::Interactive);
        assert_eq!(
            events[1].streaming_behavior,
            Some(InputStreamingBehavior::FollowUp)
        );
        assert_eq!(events[1].images, Some(vec![queued_image]));
    }

    #[tokio::test]
    async fn command_transforms_continue_through_input_hooks() {
        let scripted = ScriptedProviderPlugin::scripted([ScriptedTurn::Text("done".to_string())]);
        let provider = scripted.provider();
        let runtime = PiRuntime::builder()
            .plugin(GenerationPlugin {
                value: 7,
                duplicate_command: false,
            })
            .plugin(SuffixInputPlugin)
            .provider_plugin(scripted)
            .build()
            .unwrap();

        let outcome = runtime.submit_text("/generation").await.unwrap();
        assert!(matches!(outcome, TextSubmissionOutcome::Agent(_)));
        let requests = provider.requests();
        assert!(matches!(
            &requests[0].messages[0],
            Message::User(user)
                if matches!(&user.content[0], ContentBlock::Text(text)
                    if text.text == "7|input")
        ));
    }

    #[tokio::test]
    async fn prepared_command_retains_the_original_input_for_product_presentation() {
        let runtime = PiRuntime::builder()
            .plugin(GenerationPlugin {
                value: 7,
                duplicate_command: false,
            })
            .plugin(SuffixInputPlugin)
            .provider_plugin(ScriptedProviderPlugin::scripted([]))
            .build()
            .unwrap();

        let PreparedTextSubmission::Agent(prepared) = runtime
            .prepare_text_submission("/generation focus")
            .await
            .unwrap()
        else {
            panic!("expected an agent submission");
        };

        assert_eq!(prepared.display_text(), "/generation focus");
        assert_eq!(prepared.text(), "7|input");
    }

    #[tokio::test]
    async fn queued_command_retains_the_original_input_for_product_presentation() {
        let runtime = PiRuntime::builder()
            .plugin(GenerationPlugin {
                value: 7,
                duplicate_command: false,
            })
            .plugin(SuffixInputPlugin)
            .provider_plugin(ScriptedProviderPlugin::scripted([]))
            .build()
            .unwrap();

        let QueuedTextOutcome::Message {
            display_text, text, ..
        } = runtime
            .process_queued_input("/generation focus", None, InputStreamingBehavior::Steer)
            .await
            .unwrap()
        else {
            panic!("expected a queued message");
        };

        assert_eq!(display_text, "/generation focus");
        assert_eq!(text, "7|input");
    }

    #[tokio::test]
    async fn reload_rebuilds_factory_backed_plugins_as_one_generation() {
        let builds = Arc::new(AtomicUsize::new(0));
        let builds_for_factory = Arc::clone(&builds);
        let runtime = PiRuntime::builder()
            .provider_plugin(ScriptedProviderPlugin::scripted([]))
            .plugin_factory(move || GenerationPlugin {
                value: builds_for_factory.fetch_add(1, Ordering::SeqCst) + 1,
                duplicate_command: false,
            })
            .build()
            .unwrap();

        assert_eq!(runtime.generation(), 1);
        assert_eq!(generation_command(&runtime).await, "1");
        let report = runtime.reload().await.unwrap();
        assert_eq!(report.previous_generation, 1);
        assert_eq!(report.generation, 2);
        assert_eq!(runtime.generation(), 2);
        assert_eq!(generation_command(&runtime).await, "2");
    }

    #[tokio::test]
    async fn failed_reload_keeps_the_previous_generation_intact() {
        let builds = Arc::new(AtomicUsize::new(0));
        let builds_for_factory = Arc::clone(&builds);
        let runtime = PiRuntime::builder()
            .provider_plugin(ScriptedProviderPlugin::scripted([]))
            .plugin_factory(move || {
                let value = builds_for_factory.fetch_add(1, Ordering::SeqCst) + 1;
                GenerationPlugin {
                    value,
                    duplicate_command: value > 1,
                }
            })
            .build()
            .unwrap();

        assert_eq!(generation_command(&runtime).await, "1");
        let error = runtime.reload().await.unwrap_err();
        assert!(error.to_string().contains("duplicate command"));
        assert_eq!(runtime.generation(), 1);
        assert_eq!(generation_command(&runtime).await, "1");
    }

    #[tokio::test]
    async fn factory_load_failure_keeps_the_previous_generation_intact() {
        let builds = Arc::new(AtomicUsize::new(0));
        let builds_for_factory = Arc::clone(&builds);
        let runtime = PiRuntime::builder()
            .provider_plugin(ScriptedProviderPlugin::scripted([]))
            .try_plugin_factory(move || {
                let value = builds_for_factory.fetch_add(1, Ordering::SeqCst) + 1;
                if value > 1 {
                    Err("fixture load failed")
                } else {
                    Ok(GenerationPlugin {
                        value,
                        duplicate_command: false,
                    })
                }
            })
            .build()
            .unwrap();

        assert_eq!(generation_command(&runtime).await, "1");
        let error = runtime.reload().await.unwrap_err();
        assert!(error.to_string().contains("fixture load failed"));
        assert_eq!(runtime.generation(), 1);
        assert_eq!(generation_command(&runtime).await, "1");
    }

    struct GenerationLeasePlugin {
        value: usize,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[pi_plugin::plugin]
    impl Plugin for GenerationLeasePlugin {
        fn id(&self) -> PluginId {
            PluginId::new("generation-lease")
        }

        async fn input(
            &self,
            _context: InputContext,
            event: InputEvent,
        ) -> Result<InputPatch, PluginError> {
            if event.text != "lease" {
                return Ok(InputPatch::Continue);
            }
            self.entered.notify_one();
            self.release.notified().await;
            Ok(InputPatch::Transform {
                text: format!("input-{}", self.value),
                images: None,
            })
        }

        async fn before_agent_start(
            &self,
            _context: AgentPluginContext,
            event: BeforeAgentStartEvent,
        ) -> Result<BeforeAgentStartPatch, PluginError> {
            Ok(BeforeAgentStartPatch {
                prompt_state: None,
                prompt_contributions: Vec::new(),
                system_prompt: Some(format!("{}|hook-{}", event.system_prompt, self.value)),
                messages: Vec::new(),
            })
        }
    }

    #[tokio::test]
    async fn text_submission_holds_one_generation_across_input_and_prompt() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let builds = Arc::new(AtomicUsize::new(0));
        let scripted = ScriptedProviderPlugin::scripted([ScriptedTurn::Text("done".to_string())]);
        let provider = scripted.provider();
        let runtime = PiRuntime::builder()
            .provider_plugin(scripted)
            .plugin_factory({
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                move || GenerationLeasePlugin {
                    value: builds.fetch_add(1, Ordering::SeqCst) + 1,
                    entered: Arc::clone(&entered),
                    release: Arc::clone(&release),
                }
            })
            .build()
            .unwrap();

        let submit = {
            let runtime = runtime.clone();
            tokio::spawn(async move { runtime.submit_text("lease").await.unwrap() })
        };
        entered.notified().await;
        let reload = {
            let runtime = runtime.clone();
            tokio::spawn(async move { runtime.reload().await.unwrap() })
        };
        tokio::task::yield_now().await;
        assert_eq!(runtime.generation(), 1);

        release.notify_one();
        let TextSubmissionOutcome::Agent(_) = submit.await.unwrap() else {
            panic!("expected agent run")
        };
        assert_eq!(reload.await.unwrap().generation, 2);

        let requests = provider.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].system_prompt.ends_with("|hook-1"));
        assert!(matches!(&requests[0].messages[0], Message::User(message)
            if matches!(&message.content[0], ContentBlock::Text(text) if text.text == "input-1")));
    }

    struct PromptHookPlugin {
        id: &'static str,
        suffix: &'static str,
        inject: Option<&'static str>,
    }

    #[pi_plugin::plugin]
    impl Plugin for PromptHookPlugin {
        fn id(&self) -> PluginId {
            PluginId::new(self.id)
        }

        async fn before_agent_start(
            &self,
            _context: AgentPluginContext,
            event: BeforeAgentStartEvent,
        ) -> Result<BeforeAgentStartPatch, PluginError> {
            Ok(BeforeAgentStartPatch {
                prompt_state: None,
                prompt_contributions: Vec::new(),
                system_prompt: Some(format!("{}{}", event.system_prompt, self.suffix)),
                messages: self
                    .inject
                    .map(|text| {
                        vec![Message::custom(CustomMessage {
                            custom_type: "fixture-context".to_string(),
                            content: CustomMessageContent::Text(text.to_string()),
                            display: false,
                            details: None,
                            timestamp_ms: 1,
                        })]
                    })
                    .unwrap_or_default(),
            })
        }
    }

    struct FailingPromptHook;

    #[pi_plugin::plugin]
    impl Plugin for FailingPromptHook {
        fn id(&self) -> PluginId {
            PluginId::new("failing-prompt")
        }

        async fn before_agent_start(
            &self,
            _context: AgentPluginContext,
            _event: BeforeAgentStartEvent,
        ) -> Result<BeforeAgentStartPatch, PluginError> {
            Err(PluginError::Registration(
                "intentional prompt hook failure".to_string(),
            ))
        }
    }

    #[tokio::test]
    async fn before_agent_start_failure_is_diagnostic_and_does_not_abort_the_run() {
        let scripted = ScriptedProviderPlugin::scripted([ScriptedTurn::Text("used".to_string())]);
        let provider = scripted.provider();
        let runtime = PiRuntime::builder()
            .plugin(FailingPromptHook)
            .provider_plugin(scripted)
            .build()
            .unwrap();
        let outcome = runtime.prompt("hello").await.unwrap();
        assert_eq!(provider.requests().len(), 1);
        assert!(
            outcome.new_messages.iter().any(|message| matches!(message,
            Message::Assistant(message)
                if matches!(&message.content[0], ContentBlock::Text(text) if text.text == "used")))
        );
        let state = runtime.agent().state();
        assert!(!state.is_running);
        assert!(!state.messages.is_empty());
        assert!(runtime.plugin_diagnostics().iter().any(|diagnostic| {
            diagnostic.plugin_id == PluginId::new("failing-prompt")
                && diagnostic.hook.as_str() == "before_agent_start"
                && diagnostic
                    .message
                    .contains("intentional prompt hook failure")
        }));
    }

    struct ReplaceMessageEnd;

    struct WrongMessageEndRole;

    #[pi_plugin::plugin]
    impl Plugin for WrongMessageEndRole {
        fn id(&self) -> PluginId {
            PluginId::new("wrong-message-end-role")
        }

        async fn message_end(
            &self,
            _context: AgentPluginContext,
            event: MessageEndEvent,
        ) -> Result<MessageEndPatch, PluginError> {
            Ok(MessageEndPatch {
                message: matches!(event.message, Message::User(_)).then(|| {
                    Message::custom(CustomMessage {
                        custom_type: "wrong-role".to_string(),
                        content: CustomMessageContent::Text("wrong".to_string()),
                        display: false,
                        details: None,
                        timestamp_ms: 1,
                    })
                }),
            })
        }
    }

    #[pi_plugin::plugin]
    impl Plugin for ReplaceMessageEnd {
        fn id(&self) -> PluginId {
            PluginId::new("replace-message-end")
        }

        async fn message_end(
            &self,
            _context: AgentPluginContext,
            event: MessageEndEvent,
        ) -> Result<MessageEndPatch, PluginError> {
            let message = match event.message {
                Message::User(mut user) => {
                    user.content = vec![ContentBlock::Text(TextContent::new("rewritten user"))];
                    Message::User(user)
                }
                Message::Assistant(assistant) => {
                    let mut assistant = (*assistant).clone();
                    assistant.content =
                        vec![ContentBlock::Text(TextContent::new("rewritten assistant"))];
                    Message::assistant(assistant)
                }
                message => message,
            };
            Ok(MessageEndPatch {
                message: Some(message),
            })
        }
    }

    #[tokio::test]
    async fn message_end_replacement_updates_provider_context_outcome_and_agent_state() {
        let scripted =
            ScriptedProviderPlugin::scripted([ScriptedTurn::Text("provider original".to_string())]);
        let provider = scripted.provider();
        let runtime = PiRuntime::builder()
            .plugin(WrongMessageEndRole)
            .plugin(ReplaceMessageEnd)
            .provider_plugin(scripted)
            .build()
            .unwrap();

        let outcome = runtime.prompt("original user").await.unwrap();
        assert!(
            matches!(&provider.requests()[0].messages[0], Message::User(user)
            if matches!(&user.content[0], ContentBlock::Text(text)
                if text.text == "rewritten user"))
        );
        assert!(matches!(&outcome.new_messages[0], Message::User(user)
            if matches!(&user.content[0], ContentBlock::Text(text)
                if text.text == "rewritten user")));
        assert!(
            matches!(&outcome.new_messages[1], Message::Assistant(assistant)
            if matches!(&assistant.content[0], ContentBlock::Text(text)
                if text.text == "rewritten assistant"))
        );
        assert_eq!(
            runtime.agent().state().messages.as_ref(),
            &outcome.final_context.messages
        );
        assert!(runtime.plugin_diagnostics().iter().any(|diagnostic| {
            diagnostic.plugin_id == PluginId::new("wrong-message-end-role")
                && diagnostic.hook.as_str() == "message_end"
                && diagnostic.message.contains("same role")
        }));
    }

    #[tokio::test]
    async fn before_agent_start_chains_prompt_per_run_without_mutating_base() {
        let scripted = ScriptedProviderPlugin::scripted([
            ScriptedTurn::Text("one".to_string()),
            ScriptedTurn::Text("two".to_string()),
        ]);
        let provider = scripted.provider();
        let runtime = PiRuntime::builder()
            .plugin(PromptHookPlugin {
                id: "prompt-a",
                suffix: "|a",
                inject: Some("injected"),
            })
            .plugin(PromptHookPlugin {
                id: "prompt-b",
                suffix: "|b",
                inject: None,
            })
            .provider_plugin(scripted)
            .agent_options(AgentOptions {
                system_prompt: "base".to_string(),
                ..AgentOptions::default()
            })
            .build()
            .unwrap();

        runtime.prompt("first").await.unwrap();
        runtime.prompt("second").await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].system_prompt, "base|a|b");
        assert_eq!(requests[1].system_prompt, "base|a|b");
        assert!(matches!(&requests[0].messages[0], Message::User(message)
            if matches!(&message.content[0], ContentBlock::Text(text) if text.text == "first")));
        assert_eq!(requests[0].messages.len(), 1);
        assert!(matches!(
            &requests[1].messages[..],
            [Message::User(_), Message::Assistant(_), Message::User(_)]
        ));
        assert!(matches!(
            &runtime.agent().state().messages[1],
            Message::Custom(message) if message.custom_type == "fixture-context"
        ));
        assert_eq!(runtime.agent().state().system_prompt, "base");
    }

    #[derive(Clone)]
    struct LifecyclePlugin {
        events: Arc<Mutex<Vec<&'static str>>>,
    }

    impl LifecyclePlugin {
        fn push(&self, event: &'static str) {
            self.events.lock().unwrap().push(event);
        }
    }

    #[pi_plugin::plugin]
    impl Plugin for LifecyclePlugin {
        fn id(&self) -> PluginId {
            PluginId::new("lifecycle")
        }

        async fn agent_start(
            &self,
            _: AgentPluginContext,
            _: AgentStartEvent,
        ) -> Result<(), PluginError> {
            self.push("agent_start");
            Ok(())
        }
        async fn agent_end(
            &self,
            _: AgentPluginContext,
            _: AgentEndEvent,
        ) -> Result<(), PluginError> {
            self.push("agent_end");
            Ok(())
        }
        async fn turn_start(
            &self,
            _: AgentPluginContext,
            _: TurnStartEvent,
        ) -> Result<(), PluginError> {
            self.push("turn_start");
            Ok(())
        }
        async fn turn_end(
            &self,
            _: AgentPluginContext,
            _: TurnEndEvent,
        ) -> Result<pi_plugin::BoundaryResult, PluginError> {
            self.push("turn_end");
            Ok(pi_plugin::BoundaryResult::default())
        }
        async fn message_start(
            &self,
            _: AgentPluginContext,
            _: MessageStartEvent,
        ) -> Result<(), PluginError> {
            self.push("message_start");
            Ok(())
        }
        async fn message_update(
            &self,
            _: AgentPluginContext,
            _: MessageUpdateEvent,
        ) -> Result<(), PluginError> {
            self.push("message_update");
            Ok(())
        }
        async fn message_end(
            &self,
            _: AgentPluginContext,
            _: MessageEndEvent,
        ) -> Result<MessageEndPatch, PluginError> {
            self.push("message_end");
            Ok(MessageEndPatch::default())
        }
        async fn tool_execution_start(
            &self,
            _: AgentPluginContext,
            _: ToolExecutionStartEvent,
        ) -> Result<(), PluginError> {
            self.push("tool_execution_start");
            Ok(())
        }
        async fn tool_execution_update(
            &self,
            _: AgentPluginContext,
            _: ToolExecutionUpdateEvent,
        ) -> Result<(), PluginError> {
            self.push("tool_execution_update");
            Ok(())
        }
        async fn tool_execution_end(
            &self,
            _: AgentPluginContext,
            _: ToolExecutionEndEvent,
        ) -> Result<(), PluginError> {
            self.push("tool_execution_end");
            Ok(())
        }
    }

    #[derive(Clone)]
    struct TurnMetadataPlugin {
        starts: Arc<Mutex<Vec<TurnStartEvent>>>,
        ends: Arc<Mutex<Vec<TurnEndEvent>>>,
    }

    #[pi_plugin::plugin]
    impl Plugin for TurnMetadataPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("turn-metadata")
        }

        async fn turn_start(
            &self,
            _context: AgentPluginContext,
            event: TurnStartEvent,
        ) -> Result<(), PluginError> {
            self.starts.lock().unwrap().push(event);
            Ok(())
        }

        async fn turn_end(
            &self,
            _context: AgentPluginContext,
            event: TurnEndEvent,
        ) -> Result<pi_plugin::BoundaryResult, PluginError> {
            self.ends.lock().unwrap().push(event);
            Ok(pi_plugin::BoundaryResult::default())
        }
    }

    #[tokio::test]
    async fn turn_hooks_receive_zero_based_indices_and_start_timestamps() {
        let starts = Arc::new(Mutex::new(Vec::new()));
        let ends = Arc::new(Mutex::new(Vec::new()));
        let runtime = PiRuntime::builder()
            .plugin(TurnMetadataPlugin {
                starts: Arc::clone(&starts),
                ends: Arc::clone(&ends),
            })
            .plugin(TestToolsPlugin::new())
            .provider_plugin(ScriptedProviderPlugin::scripted([
                ScriptedTurn::ToolCalls(vec![ToolCall::new(
                    "echo-1",
                    "echo",
                    raw_json(r#"{"text":"one"}"#),
                )]),
                ScriptedTurn::Text("done".to_string()),
            ]))
            .agent_options(AgentOptions {
                active_tools: vec!["echo".to_string()],
                ..AgentOptions::default()
            })
            .build()
            .unwrap();

        runtime.prompt("run").await.unwrap();

        let starts = starts.lock().unwrap();
        assert_eq!(
            starts
                .iter()
                .map(|event| event.turn_index)
                .collect::<Vec<_>>(),
            [0, 1]
        );
        assert!(starts.iter().all(|event| event.timestamp_ms > 0));
        let ends = ends.lock().unwrap();
        assert_eq!(
            ends.iter()
                .map(|event| event.turn_index)
                .collect::<Vec<_>>(),
            [0, 1]
        );
    }

    struct ContextToolHookPlugin;

    #[pi_plugin::plugin]
    impl Plugin for ContextToolHookPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("context-tool-hooks")
        }

        async fn context(
            &self,
            _context: AgentPluginContext,
            mut event: ContextEvent,
        ) -> Result<ContextPatch, PluginError> {
            Arc::make_mut(&mut event.messages)
                .insert(0, Message::User(UserMessage::text("context-only", 1)));
            Ok(ContextPatch {
                messages: Some(Arc::unwrap_or_clone(event.messages)),
            })
        }

        async fn tool_call(
            &self,
            _context: AgentPluginContext,
            _event: ToolCallEvent,
        ) -> Result<ToolCallPatch, PluginError> {
            Ok(ToolCallPatch {
                arguments: Some(raw_json(r#"{"text":"patched-arg"}"#)),
                block: None,
            })
        }

        async fn tool_result(
            &self,
            _context: AgentPluginContext,
            _event: ToolResultEvent,
        ) -> Result<ToolResultPatch, PluginError> {
            Ok(ToolResultPatch {
                content: Some(vec![ContentBlock::Text(TextContent::new("patched-result"))]),
                ..ToolResultPatch::default()
            })
        }
    }

    #[tokio::test]
    async fn plugin_lifecycle_context_tool_call_and_tool_result_hooks_work() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let scripted = ScriptedProviderPlugin::scripted([
            ScriptedTurn::ToolCalls(vec![ToolCall::new(
                "echo-1",
                "echo",
                raw_json(r#"{"text":"original"}"#),
            )]),
            ScriptedTurn::Text("done".to_string()),
        ]);
        let provider = scripted.provider();
        let runtime = PiRuntime::builder()
            .plugin(LifecyclePlugin {
                events: Arc::clone(&captured),
            })
            .plugin(ContextToolHookPlugin)
            .plugin(TestToolsPlugin::new())
            .provider_plugin(scripted)
            .agent_options(AgentOptions {
                active_tools: vec!["echo".to_string()],
                ..AgentOptions::default()
            })
            .build()
            .unwrap();
        let outcome = runtime.prompt("run").await.unwrap();
        let requests = provider.requests();
        assert!(matches!(&requests[0].messages[0], Message::User(message)
            if matches!(&message.content[0], ContentBlock::Text(text) if text.text == "context-only")));
        assert!(!outcome.new_messages.iter().any(|message| matches!(message, Message::User(user)
            if matches!(&user.content[0], ContentBlock::Text(text) if text.text == "context-only"))));
        let result = outcome
            .new_messages
            .iter()
            .find_map(|message| match message {
                Message::ToolResult(result) => Some(result),
                _ => None,
            })
            .unwrap();
        assert!(
            matches!(&result.content[0], ContentBlock::Text(text) if text.text == "patched-result")
        );
        let events = captured.lock().unwrap();
        for expected in [
            "agent_start",
            "turn_start",
            "message_start",
            "message_update",
            "tool_execution_start",
            "tool_execution_end",
            "turn_end",
            "agent_end",
        ] {
            assert!(events.contains(&expected), "missing {expected}: {events:?}");
        }
    }

    #[tokio::test]
    async fn full_plugin_first_tool_loop_preserves_result_order() {
        let test_tools = TestToolsPlugin::new();
        let scripted_plugin = ScriptedProviderPlugin::scripted([
            ScriptedTurn::ToolCalls(vec![
                ToolCall::new(
                    "call-1",
                    "delay",
                    raw_json(r#"{"value":"one","delayMs":80}"#),
                ),
                ToolCall::new(
                    "call-2",
                    "delay",
                    raw_json(r#"{"value":"two","delayMs":10}"#),
                ),
            ]),
            ScriptedTurn::Text("done".to_string()),
        ]);
        let provider = scripted_plugin.provider();
        let runtime = PiRuntime::builder()
            .plugin(test_tools.clone())
            .provider_plugin(scripted_plugin)
            .agent_options(AgentOptions {
                active_tools: vec!["delay".to_string()],
                ..AgentOptions::default()
            })
            .build()
            .unwrap();

        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        runtime.agent().subscribe(Arc::new(
            move |event: AgentEvent, _signal: pi_core::AbortSignal| {
                let captured = Arc::clone(&captured);
                async move {
                    captured
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(event);
                    Ok(())
                }
            },
        ));

        let outcome = runtime.prompt("run").await.unwrap();
        assert_eq!(test_tools.completions(), vec!["two", "one"]);

        let end_order = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ToolExecutionEnd { tool_call_id, .. } => Some(tool_call_id.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(end_order, vec!["call-2", "call-1"]);

        let tool_result_order = outcome
            .new_messages
            .iter()
            .filter_map(|message| match message {
                Message::ToolResult(result) => Some(result.tool_call_id.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(tool_result_order, vec!["call-1", "call-2"]);

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        let second_request_results = requests[1]
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::ToolResult(result) => Some(result.tool_call_id.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(second_request_results, vec!["call-1", "call-2"]);
        assert!(!runtime.agent().state().is_running);
    }

    #[tokio::test]
    async fn max_tool_iterations_stops_with_balanced_lifecycle() {
        let runtime = PiRuntime::builder()
            .plugin(TestToolsPlugin::new())
            .provider_plugin(ScriptedProviderPlugin::scripted([
                ScriptedTurn::ToolCalls(vec![ToolCall::new(
                    "echo-1",
                    "echo",
                    raw_json(r#"{"text":"one"}"#),
                )]),
                ScriptedTurn::ToolCalls(vec![ToolCall::new(
                    "echo-2",
                    "echo",
                    raw_json(r#"{"text":"two"}"#),
                )]),
            ]))
            .agent_options(AgentOptions {
                active_tools: vec!["echo".to_string()],
                max_tool_iterations: Some(1),
                ..AgentOptions::default()
            })
            .build()
            .unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        runtime.agent().subscribe(Arc::new(
            move |event: AgentEvent, _signal: pi_core::AbortSignal| {
                let captured = Arc::clone(&captured);
                async move {
                    captured
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(event);
                    Ok(())
                }
            },
        ));

        let outcome = runtime.prompt("loop").await.unwrap();
        assert_eq!(outcome.stop, pi_agent::AgentLoopStop::MaxToolIterations);
        assert!(
            outcome.new_messages.iter().any(|message| {
                matches!(message, Message::ToolResult(result)
                    if result.tool_call_id.as_str() == "echo-2" && result.is_error)
            }),
            "the tool call that crosses the iteration limit must receive an error result"
        );
        let events = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::TurnStart))
                .count(),
            2
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::TurnEnd { .. }))
                .count(),
            2
        );
        assert!(matches!(events.last(), Some(AgentEvent::AgentEnd { .. })));
    }

    #[tokio::test]
    async fn sequential_tool_forces_source_order_execution() {
        let test_tools = TestToolsPlugin::new();
        let runtime = PiRuntime::builder()
            .plugin(test_tools.clone())
            .provider_plugin(ScriptedProviderPlugin::scripted([
                ScriptedTurn::ToolCalls(vec![
                    ToolCall::new(
                        "call-1",
                        "sequential_delay",
                        raw_json(r#"{"value":"one","delayMs":60}"#),
                    ),
                    ToolCall::new(
                        "call-2",
                        "delay",
                        raw_json(r#"{"value":"two","delayMs":1}"#),
                    ),
                ]),
                ScriptedTurn::Text("done".to_string()),
            ]))
            .agent_options(AgentOptions {
                active_tools: vec!["sequential_delay".to_string(), "delay".to_string()],
                ..AgentOptions::default()
            })
            .build()
            .unwrap();

        runtime.prompt("run sequentially").await.unwrap();
        assert_eq!(test_tools.completions(), vec!["one", "two"]);
    }

    #[tokio::test]
    async fn malformed_provider_stream_finishes_with_error_lifecycle() {
        let runtime = PiRuntime::builder()
            .provider_plugin(ScriptedProviderPlugin::scripted([ScriptedTurn::Events(
                vec![pi_core::StreamEvent::TextDelta {
                    content_index: 0,
                    delta: "invalid".to_string(),
                }],
            )]))
            .build()
            .unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        runtime.agent().subscribe(Arc::new(
            move |event: AgentEvent, _signal: pi_core::AbortSignal| {
                let captured = Arc::clone(&captured);
                async move {
                    captured
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(event);
                    Ok(())
                }
            },
        ));

        let outcome = runtime.prompt("malformed").await.unwrap();
        assert_eq!(outcome.stop, pi_agent::AgentLoopStop::ProviderError);
        let events = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::MessageEnd {
                message: Message::Assistant(message),
            } if message.stop_reason == StopReason::Error
        )));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::TurnEnd { .. }))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::AgentEnd { .. }))
        );
    }

    #[tokio::test]
    async fn unknown_and_failed_tools_become_error_results() {
        let runtime = PiRuntime::builder()
            .plugin(TestToolsPlugin::new())
            .provider_plugin(ScriptedProviderPlugin::scripted([
                ScriptedTurn::ToolCalls(vec![
                    ToolCall::new("missing-1", "missing", raw_json("{}")),
                    ToolCall::new("fail-1", "fail", raw_json("{}")),
                ]),
                ScriptedTurn::Text("recovered".to_string()),
            ]))
            .agent_options(AgentOptions {
                active_tools: vec!["fail".to_string()],
                ..AgentOptions::default()
            })
            .build()
            .unwrap();

        let outcome = runtime.prompt("fail safely").await.unwrap();
        let results = outcome
            .new_messages
            .iter()
            .filter_map(|message| match message {
                Message::ToolResult(result) => Some(result),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|result| result.is_error));
        assert_eq!(results[0].tool_call_id.as_str(), "missing-1");
        assert_eq!(results[1].tool_call_id.as_str(), "fail-1");
    }

    #[tokio::test]
    async fn aborting_provider_wait_emits_aborted_message_and_settles() {
        let runtime = PiRuntime::builder()
            .provider_plugin(ScriptedProviderPlugin::scripted([
                ScriptedTurn::WaitForAbort,
            ]))
            .build()
            .unwrap();
        let runner = runtime.clone();
        let task = tokio::spawn(async move { runner.prompt("wait").await });
        tokio::time::timeout(Duration::from_secs(1), async {
            while !runtime.agent().state().is_running {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        runtime.abort();
        let outcome = task.await.unwrap().unwrap();
        assert_eq!(outcome.stop, pi_agent::AgentLoopStop::Aborted);
        assert!(!runtime.agent().state().is_running);
        let last = outcome.new_messages.last().unwrap();
        assert!(matches!(
            last,
            Message::Assistant(message) if message.stop_reason == StopReason::Aborted
        ));
    }

    struct SettlingListener {
        started: Arc<AtomicBool>,
        settled: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl AgentEventListener for SettlingListener {
        async fn on_event(
            &self,
            event: AgentEvent,
            _signal: pi_core::AbortSignal,
        ) -> Result<(), pi_agent::EventError> {
            if matches!(event, AgentEvent::AgentEnd { .. }) {
                self.started.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                self.settled.store(true, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn agent_remains_running_until_agent_end_listener_settles() {
        let runtime = PiRuntime::builder()
            .provider_plugin(ScriptedProviderPlugin::scripted([ScriptedTurn::Text(
                "done".to_string(),
            )]))
            .build()
            .unwrap();
        let started = Arc::new(AtomicBool::new(false));
        let settled = Arc::new(AtomicBool::new(false));
        runtime.agent().subscribe(Arc::new(SettlingListener {
            started: Arc::clone(&started),
            settled: Arc::clone(&settled),
        }));
        let runner = runtime.clone();
        let task = tokio::spawn(async move { runner.prompt("settle").await });

        tokio::time::timeout(Duration::from_secs(1), async {
            while !started.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(runtime.agent().state().is_running);
        assert!(!settled.load(Ordering::SeqCst));

        task.await.unwrap().unwrap();
        assert!(settled.load(Ordering::SeqCst));
        assert!(!runtime.agent().state().is_running);
    }

    struct BlockEchoPlugin;

    #[pi_plugin::plugin]
    impl Plugin for BlockEchoPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("block-echo")
        }

        async fn tool_call(
            &self,
            _context: AgentPluginContext,
            event: ToolCallEvent,
        ) -> Result<ToolCallPatch, PluginError> {
            Ok(if event.tool_call.name == "echo" {
                ToolCallPatch {
                    arguments: None,
                    block: Some(ToolCallBlock {
                        reason: "blocked by test".to_string(),
                        terminate: false,
                    }),
                }
            } else {
                ToolCallPatch::default()
            })
        }
    }

    struct PatchToolResultPlugin;

    #[pi_plugin::plugin]
    impl Plugin for PatchToolResultPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("patch-tool-result")
        }

        async fn tool_result(
            &self,
            _context: AgentPluginContext,
            _event: ToolResultEvent,
        ) -> Result<ToolResultPatch, PluginError> {
            Ok(ToolResultPatch {
                content: Some(vec![ContentBlock::Text(TextContent::new("patched"))]),
                ..ToolResultPatch::default()
            })
        }
    }

    #[tokio::test]
    async fn plugin_can_block_tool_and_blocked_call_skips_after_hook() {
        let runtime = PiRuntime::builder()
            .plugin(TestToolsPlugin::new())
            .plugin(BlockEchoPlugin)
            .plugin(PatchToolResultPlugin)
            .provider_plugin(ScriptedProviderPlugin::scripted([
                ScriptedTurn::ToolCalls(vec![ToolCall::new(
                    "echo-1",
                    "echo",
                    raw_json(r#"{"text":"original"}"#),
                )]),
                ScriptedTurn::Text("done".to_string()),
            ]))
            .agent_options(AgentOptions {
                active_tools: vec!["echo".to_string()],
                ..AgentOptions::default()
            })
            .build()
            .unwrap();

        let outcome = runtime.prompt("block").await.unwrap();
        let result = outcome
            .new_messages
            .iter()
            .find_map(|message| match message {
                Message::ToolResult(result) => Some(result),
                _ => None,
            })
            .unwrap();
        let text = result.content.iter().find_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        });
        assert_eq!(text, Some("blocked by test"));
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn tool_result_hook_patches_executed_result() {
        let runtime = PiRuntime::builder()
            .plugin(TestToolsPlugin::new())
            .plugin(PatchToolResultPlugin)
            .provider_plugin(ScriptedProviderPlugin::scripted([
                ScriptedTurn::ToolCalls(vec![ToolCall::new(
                    "echo-1",
                    "echo",
                    raw_json(r#"{"text":"original"}"#),
                )]),
                ScriptedTurn::Text("done".to_string()),
            ]))
            .agent_options(AgentOptions {
                active_tools: vec!["echo".to_string()],
                ..AgentOptions::default()
            })
            .build()
            .unwrap();

        let outcome = runtime.prompt("patch").await.unwrap();
        let result = outcome
            .new_messages
            .iter()
            .find_map(|message| match message {
                Message::ToolResult(result) => Some(result),
                _ => None,
            })
            .unwrap();
        let text = result.content.iter().find_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        });
        assert_eq!(text, Some("patched"));
        assert!(!result.is_error);
    }

    #[tokio::test]
    async fn queued_tool_update_precedes_execution_end() {
        let runtime = PiRuntime::builder()
            .plugin(TestToolsPlugin::new())
            .provider_plugin(ScriptedProviderPlugin::scripted([
                ScriptedTurn::ToolCalls(vec![ToolCall::new("update-1", "update", raw_json("{}"))]),
                ScriptedTurn::Text("done".to_string()),
            ]))
            .agent_options(AgentOptions {
                active_tools: vec!["update".to_string()],
                ..AgentOptions::default()
            })
            .build()
            .unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        runtime.agent().subscribe(Arc::new(
            move |event: AgentEvent, _signal: pi_core::AbortSignal| {
                let captured = Arc::clone(&captured);
                async move {
                    captured
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(event);
                    Ok(())
                }
            },
        ));

        runtime.prompt("update").await.unwrap();
        let events = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let update_index = events
            .iter()
            .position(|event| matches!(event, AgentEvent::ToolExecutionUpdate { .. }))
            .unwrap();
        let end_index = events
            .iter()
            .position(|event| matches!(event, AgentEvent::ToolExecutionEnd { .. }))
            .unwrap();
        assert!(update_index < end_index);
    }

    #[tokio::test]
    async fn aborting_running_tool_settles_batch() {
        let runtime = PiRuntime::builder()
            .plugin(TestToolsPlugin::new())
            .provider_plugin(ScriptedProviderPlugin::scripted([
                ScriptedTurn::ToolCalls(vec![ToolCall::new(
                    "wait-1",
                    "wait_for_abort",
                    raw_json("{}"),
                )]),
                ScriptedTurn::Text("must not be requested".to_string()),
            ]))
            .agent_options(AgentOptions {
                active_tools: vec!["wait_for_abort".to_string()],
                ..AgentOptions::default()
            })
            .build()
            .unwrap();
        let started = Arc::new(AtomicBool::new(false));
        let started_for_listener = Arc::clone(&started);
        runtime.agent().subscribe(Arc::new(
            move |event: AgentEvent, _signal: pi_core::AbortSignal| {
                let started = Arc::clone(&started_for_listener);
                async move {
                    if matches!(event, AgentEvent::ToolExecutionStart { .. }) {
                        started.store(true, Ordering::SeqCst);
                    }
                    Ok(())
                }
            },
        ));
        let runner = runtime.clone();
        let task = tokio::spawn(async move { runner.prompt("wait").await });
        tokio::time::timeout(Duration::from_secs(1), async {
            while !started.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        runtime.abort();
        let outcome = task.await.unwrap().unwrap();
        assert!(!runtime.agent().state().is_running);
        assert!(
            outcome.new_messages.iter().any(|message| {
                matches!(message, Message::ToolResult(result) if result.is_error)
            })
        );
    }

    #[tokio::test]
    async fn follow_up_after_text_turn_keeps_run_alive() {
        let runtime = PiRuntime::builder()
            .provider_plugin(ScriptedProviderPlugin::scripted([
                ScriptedTurn::Text("first".to_string()),
                ScriptedTurn::Text("second".to_string()),
            ]))
            .build()
            .unwrap();
        let queued = Arc::new(AtomicBool::new(false));
        let agent = runtime.agent().clone();
        let queued_for_listener = Arc::clone(&queued);
        runtime.agent().subscribe(Arc::new(
            move |event: AgentEvent, _signal: pi_core::AbortSignal| {
                let agent = agent.clone();
                let queued = Arc::clone(&queued_for_listener);
                async move {
                    if matches!(event, AgentEvent::TurnEnd { .. })
                        && !queued.swap(true, Ordering::SeqCst)
                    {
                        agent.follow_up(Message::User(UserMessage::text("follow", 1)));
                    }
                    Ok(())
                }
            },
        ));

        let outcome = runtime.prompt("start").await.unwrap();
        assert_eq!(
            assistant_texts(&outcome.new_messages),
            vec!["first", "second"]
        );
    }

    #[tokio::test]
    async fn steering_after_text_turn_keeps_run_alive() {
        let runtime = PiRuntime::builder()
            .provider_plugin(ScriptedProviderPlugin::scripted([
                ScriptedTurn::Text("first".to_string()),
                ScriptedTurn::Text("second".to_string()),
            ]))
            .build()
            .unwrap();
        let steered = Arc::new(AtomicBool::new(false));
        let agent = runtime.agent().clone();
        let steered_for_listener = Arc::clone(&steered);
        runtime.agent().subscribe(Arc::new(
            move |event: AgentEvent, _signal: pi_core::AbortSignal| {
                let agent = agent.clone();
                let steered = Arc::clone(&steered_for_listener);
                async move {
                    if matches!(event, AgentEvent::TurnEnd { .. })
                        && !steered.swap(true, Ordering::SeqCst)
                    {
                        agent.steer(Message::User(UserMessage::text("steer", 1)));
                    }
                    Ok(())
                }
            },
        ));

        let outcome = runtime.prompt("start").await.unwrap();
        assert_eq!(
            assistant_texts(&outcome.new_messages),
            vec!["first", "second"]
        );
    }

    #[tokio::test]
    async fn all_registered_tools_are_selected_before_first_render_and_not_reselected_on_reload() {
        let prepares = Arc::new(AtomicUsize::new(0));
        let plugins = Arc::new(AtomicUsize::new(0));
        let renders = Arc::new(Mutex::new(Vec::new()));
        let runtime = PiRuntime::builder()
            .provider_plugin_factory(|| ScriptedProviderPlugin::scripted([]))
            .plugin_factory({
                let plugins = Arc::clone(&plugins);
                move || {
                    plugins.fetch_add(1, Ordering::SeqCst);
                    TestToolsPlugin::new()
                }
            })
            .all_tools_active()
            .system_prompt(SystemPrompt::dynamic({
                let prepares = Arc::clone(&prepares);
                let renders = Arc::clone(&renders);
                move |_: &WorkspaceSnapshot| {
                    prepares.fetch_add(1, Ordering::SeqCst);
                    let renders = Arc::clone(&renders);
                    Ok(PreparedSystemPrompt::new(
                        move |context: PromptContext<'_>| {
                            let tools = context
                                .active_tools
                                .iter()
                                .map(|tool| tool.name.clone())
                                .collect::<Vec<_>>();
                            assert!(!tools.is_empty());
                            renders.lock().unwrap().push(tools.clone());
                            Ok(PromptOutput::new(tools.join(",")))
                        },
                    ))
                }
            }))
            .build()
            .unwrap();
        let all_tools = runtime
            .tool_specs()
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>();
        assert_eq!(runtime.active_tools(), all_tools);
        assert_eq!(*renders.lock().unwrap(), vec![all_tools]);
        assert_eq!(plugins.load(Ordering::SeqCst), 1);
        assert_eq!(prepares.load(Ordering::SeqCst), 1);
        let state = runtime.agent().state();
        runtime
            .restore_state(RuntimeRestoreState {
                provider_id: state.provider_id,
                model_id: state.model_id,
                thinking_level: state.thinking_level,
                active_tools: state.active_tools,
                messages: state.messages.as_ref().clone(),
            })
            .unwrap();
        assert_eq!(renders.lock().unwrap().len(), 1);

        runtime.set_active_tools(["echo"]).unwrap();
        runtime.reload().await.unwrap();
        assert_eq!(runtime.active_tools(), ["echo"]);
        assert_eq!(runtime.agent().state().system_prompt, "echo");
        assert_eq!(plugins.load(Ordering::SeqCst), 2);
        assert_eq!(prepares.load(Ordering::SeqCst), 2);

        let default_runtime = PiRuntime::builder()
            .plugin(TestToolsPlugin::new())
            .build()
            .unwrap();
        assert!(default_runtime.active_tools().is_empty());
    }

    #[test]
    fn restored_initial_tool_selection_filters_missing_names_before_render() {
        let runtime = PiRuntime::builder()
            .plugin(TestToolsPlugin::new())
            .restored_active_tools(vec![
                "removed".into(),
                "echo".into(),
                "delay".into(),
                "echo".into(),
            ])
            .system_prompt(SystemPrompt::dynamic(|_: &WorkspaceSnapshot| {
                Ok(PreparedSystemPrompt::new(|context: PromptContext<'_>| {
                    let tools = context
                        .active_tools
                        .iter()
                        .map(|tool| tool.name.as_str())
                        .collect::<Vec<_>>();
                    assert_eq!(tools, ["echo", "delay"]);
                    Ok(PromptOutput::new(tools.join(",")))
                }))
            }))
            .build()
            .unwrap();
        assert_eq!(runtime.active_tools(), ["echo", "delay"]);
    }

    #[test]
    fn explicit_unknown_initial_tools_are_rejected_with_a_final_prompt() {
        let result = PiRuntime::builder()
            .system_prompt(SystemPrompt::Final("Exact prompt".into()))
            .agent_options(AgentOptions {
                active_tools: vec!["not_registered".into()],
                ..AgentOptions::default()
            })
            .build();
        assert!(
            matches!(result, Err(RuntimeError::Build(message)) if message.contains("not_registered"))
        );
    }

    #[tokio::test]
    async fn domain_prompt_updates_restore_and_reload_are_atomic() {
        let revision = Arc::new(AtomicUsize::new(1));
        let prepare_count = Arc::new(AtomicUsize::new(0));
        let reject_render = Arc::new(AtomicBool::new(false));
        let source_revision = Arc::clone(&revision);
        let source_prepares = Arc::clone(&prepare_count);
        let source_reject_render = Arc::clone(&reject_render);
        let cwd = std::env::current_dir().unwrap();
        let runtime = PiRuntime::builder()
            .provider_plugin(ScriptedProviderPlugin::scripted([]))
            .plugin(TestToolsPlugin::new())
            .agent_options(AgentOptions {
                active_tools: vec!["echo".to_string()],
                cwd: cwd.clone(),
                ..AgentOptions::default()
            })
            .system_prompt(SystemPrompt::dynamic(
                move |workspace: &WorkspaceSnapshot| {
                    source_prepares.fetch_add(1, Ordering::SeqCst);
                    let revision = source_revision.load(Ordering::SeqCst);
                    if revision == 0 {
                        return Err("domain resource preparation failed".to_string());
                    }
                    let reject_render = Arc::clone(&source_reject_render);
                    let mut prompt =
                        PreparedSystemPrompt::new(move |context: PromptContext<'_>| {
                            if reject_render.load(Ordering::SeqCst) {
                                return Err("domain prompt render failed".to_string());
                            }
                            let names = context
                                .active_tools
                                .iter()
                                .map(|tool| tool.name.clone())
                                .collect::<Vec<_>>();
                            Ok(PromptOutput {
                                system_prompt: format!("domain {revision}: {}", names.join(",")),
                                options: Some(domain_prompt_options(
                                    revision,
                                    &names,
                                    context.workspace.cwd(),
                                )),
                                ..Default::default()
                            })
                        });
                    prompt.resource_options = Some(revision_options(revision));
                    prompt.diagnostics.push(ResourceDiagnostic {
                        kind: DiagnosticKind::Warning,
                        message: format!("domain diagnostic {revision}"),
                        path: workspace.cwd().join("policy.md"),
                    });
                    Ok(prompt)
                },
            ))
            .build()
            .unwrap();
        assert_eq!(runtime.agent().state().system_prompt, "domain 1: echo");
        assert_eq!(
            json_string_member(&runtime.prompt_options().unwrap(), "cwd"),
            cwd.to_string_lossy()
        );
        assert_eq!(
            runtime.resource_diagnostics()[0].path,
            cwd.join("policy.md")
        );

        revision.store(2, Ordering::SeqCst);
        runtime.set_active_tools(["delay", "delay"]).unwrap();
        assert_eq!(runtime.active_tools(), vec!["delay"]);
        assert_eq!(runtime.agent().state().system_prompt, "domain 1: delay");
        assert_eq!(
            json_member(&runtime.prompt_options().unwrap(), "selectedTools")
                .get()
                .as_bytes(),
            br#"["delay"]"#
        );
        assert_eq!(prepare_count.load(Ordering::SeqCst), 1);
        assert!(matches!(
            runtime.set_active_tools(["missing"]),
            Err(RuntimeError::UnknownTools(_))
        ));

        reject_render.store(true, Ordering::SeqCst);
        let before = runtime.agent().state();
        let before_options = runtime.prompt_options();
        assert!(matches!(
            runtime.set_active_tools(["echo"]),
            Err(RuntimeError::Build(_))
        ));
        assert_eq!(runtime.active_tools(), before.active_tools);
        assert_eq!(runtime.agent().state().system_prompt, before.system_prompt);
        let after_options = runtime.prompt_options();
        assert!(option_wire_eq(
            after_options.as_ref(),
            before_options.as_ref()
        ));

        let restore = RuntimeRestoreState {
            provider_id: before.provider_id,
            model_id: before.model_id,
            thinking_level: before.thinking_level,
            active_tools: vec!["echo".to_string()],
            messages: Vec::new(),
        };
        assert!(matches!(
            runtime.restore_state(restore.clone()),
            Err(RuntimeError::Build(_))
        ));
        assert_eq!(runtime.active_tools(), vec!["delay"]);
        reject_render.store(false, Ordering::SeqCst);
        runtime.restore_state(restore).unwrap();
        assert_eq!(runtime.agent().state().system_prompt, "domain 1: echo");
        assert_eq!(
            json_member(&runtime.prompt_options().unwrap(), "selectedTools")
                .get()
                .as_bytes(),
            br#"["echo"]"#
        );

        let report = runtime.reload().await.unwrap();
        assert_eq!(report.generation, 2);
        assert_eq!(runtime.agent().state().system_prompt, "domain 2: echo");
        assert!(
            runtime
                .resource_options()
                .is_some_and(|options| options.wire_eq(&revision_options(2)))
        );
        assert_eq!(
            report.resource_diagnostics[0].message,
            "domain diagnostic 2"
        );
        assert_eq!(prepare_count.load(Ordering::SeqCst), 2);

        revision.store(0, Ordering::SeqCst);
        assert!(matches!(
            runtime.reload().await,
            Err(RuntimeError::Build(_))
        ));
        assert_eq!(runtime.generation(), 2);
        assert_eq!(runtime.agent().state().system_prompt, "domain 2: echo");
        assert!(
            runtime
                .resource_options()
                .is_some_and(|options| options.wire_eq(&revision_options(2)))
        );
        assert_eq!(runtime.resource_diagnostics(), report.resource_diagnostics);
    }

    #[tokio::test]
    async fn standalone_completion_pins_its_generation_without_blocking_reload() {
        let scripted = ScriptedProviderPlugin::scripted([ScriptedTurn::WaitForAbort]);
        let provider = scripted.provider();
        let runtime = PiRuntime::builder()
            .provider_plugin(scripted)
            .build()
            .unwrap();
        let old_context = runtime.plugin_context_handle(PluginContextScope::Base);
        let (abort, signal) = AbortHandle::new();
        let mut completion = Box::pin(runtime.complete(
            RuntimeCompletionRequest {
                system_prompt: "review".to_string(),
                messages: vec![Message::User(UserMessage::text("history", 1))],
                model: None,
                thinking_level: ThinkingLevel::Off,
                thinking_budgets: None,
                max_output_tokens: None,
                cache_retention: None,
                routing_session_id: None,
            },
            signal,
        ));
        tokio::select! {
            result = &mut completion => panic!("completion ended before cancellation: {result:?}"),
            () = async {
                while provider.requests().is_empty() {
                    tokio::task::yield_now().await;
                }
            } => {},
        }
        tokio::time::timeout(Duration::from_secs(1), runtime.reload())
            .await
            .expect("standalone completion must not hold the parent reload mutex")
            .unwrap();
        assert!(old_context.access_for_adapter().is_ok());
        abort.abort();
        assert!(matches!(completion.await, Err(RuntimeError::Aborted)));
        assert!(matches!(
            old_context.access_for_adapter(),
            Err(pi_plugin::PluginContextError::Retired)
        ));
    }

    #[tokio::test]
    async fn standalone_completion_retries_transient_failures_with_runtime_policy() {
        let scripted = ScriptedProviderPlugin::scripted([
            ScriptedTurn::Error("stream ended before a terminal response event".to_string()),
            ScriptedTurn::Text("summary recovered".to_string()),
        ]);
        let provider = scripted.provider();
        let runtime = PiRuntime::builder()
            .provider_plugin(scripted)
            .completion_retry_policy(CompletionRetryPolicy {
                enabled: true,
                max_retries: 2,
                base_delay_ms: 0,
            })
            .build()
            .unwrap();
        let (_, signal) = AbortHandle::new();

        let response = runtime
            .complete(
                RuntimeCompletionRequest {
                    system_prompt: "summarize".to_string(),
                    messages: vec![Message::User(UserMessage::text("history", 1))],
                    model: None,
                    thinking_level: ThinkingLevel::Off,
                    thinking_budgets: None,
                    max_output_tokens: Some(2_048),
                    cache_retention: None,
                    routing_session_id: None,
                },
                signal,
            )
            .await
            .unwrap();

        assert_eq!(provider.requests().len(), 2);
        assert!(matches!(
            &response.content[0],
            ContentBlock::Text(text) if text.text == "summary recovered"
        ));
    }

    #[tokio::test]
    async fn final_and_fallback_prompts_allow_tool_changes_without_assembly() {
        for (system_prompt, expected) in [
            (Some(SystemPrompt::Final("final".to_string())), "final"),
            (None, "fallback"),
        ] {
            let mut builder = PiRuntime::builder()
                .plugin(TestToolsPlugin::new())
                .provider_plugin(ScriptedProviderPlugin::scripted([]))
                .agent_options(AgentOptions {
                    system_prompt: "fallback".to_string(),
                    ..AgentOptions::default()
                });
            if let Some(prompt) = system_prompt {
                builder = builder.system_prompt(prompt);
            }
            let runtime = builder.build().unwrap();
            runtime.set_active_tools(["echo", "echo"]).unwrap();
            assert_eq!(runtime.active_tools(), vec!["echo"]);
            assert_eq!(runtime.agent().state().system_prompt, expected);
            assert!(runtime.prompt_options().is_none());
            runtime.reload().await.unwrap();
            assert_eq!(runtime.active_tools(), vec!["echo"]);
            assert_eq!(runtime.agent().state().system_prompt, expected);
            assert!(runtime.resource_options().is_none());
        }
    }

    fn assistant_texts(messages: &[Message]) -> Vec<&str> {
        messages
            .iter()
            .filter_map(|message| match message {
                Message::Assistant(message) => {
                    message.content.iter().find_map(|block| match block {
                        ContentBlock::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    })
                }
                _ => None,
            })
            .collect()
    }
}
