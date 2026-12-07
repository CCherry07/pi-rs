#![forbid(unsafe_code)]

mod builder;
mod ephemeral;
mod generation;
mod models;
mod prompt;
mod summarization;

pub use builder::PiRuntimeBuilder;
pub use prompt::{
    DiagnosticKind, PreparedSystemPrompt, PromptContext, PromptOutput, ResourceDiagnostic,
    SystemPrompt, SystemPromptFactory, SystemPromptRenderer,
};

use std::sync::{Arc, RwLock};

use futures::StreamExt;
use pi_agent::{
    Agent, AgentConfigurationPatch, AgentLoopOutcome, AgentRestoreState, AgentRuntime,
    AgentStateSnapshot, PreparedAgentConfiguration, PreparedAgentModelConfiguration, PromptInput,
    StreamAssembler,
};
use pi_core::{
    AbortHandle, AbortSignal, AssistantMessage, ContentBlock, Environment, ImageContent, Message,
    ModelId, ModelSelection, ModelSpec, PluginId, ProviderId, RunId, StreamEvent, TextContent,
    ThinkingBudgets, ThinkingLevel, UserMessage,
};
use pi_plugin::{
    AgentSettledEvent, CommandContext, CommandOutcome, CommandSource, CommandSpec, ContextParts,
    InputEvent, InputPatch, InputSource, InputStreamingBehavior, PluginContextHandle,
    PluginContextScope, PluginDiagnostic, ProviderCallContext, ProviderRequest,
    is_retryable_provider_error_message,
};
use pi_utils::time::unix_timestamp_ms as now_ms;

use crate::builder::ToolSelection;
use crate::generation::{RuntimeBlueprint, RuntimeGeneration, assemble_prompt, build_generation};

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
    pub(crate) agent: Agent,
    pub(crate) env: Environment,
    pub(crate) blueprint: Arc<RuntimeBlueprint>,
    pub(crate) generation: Arc<RwLock<Arc<RuntimeGeneration>>>,
    pub(crate) reload_lock: Arc<tokio::sync::Mutex<()>>,
}

impl PiRuntime {
    pub fn builder() -> PiRuntimeBuilder {
        PiRuntimeBuilder::new()
    }

    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    pub fn env(&self) -> &Environment {
        &self.env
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

    pub fn presenters(&self) -> Arc<pi_plugin::PresentationRegistry> {
        self.current_generation().agent.registries().presenters()
    }

    pub fn registries(&self) -> Arc<pi_plugin::FrozenRegistries> {
        Arc::clone(self.current_generation().agent.registries())
    }

    #[cfg(feature = "ratatui")]
    pub fn tui_registry(&self) -> Arc<pi_plugin::ratatui::TuiRegistry> {
        self.current_generation().agent.registries().tui_registry()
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
            .input(&signal, event)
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
        let Some(command) = (match source {
            Some(source) => runtime.registries().command_for_source(source, name),
            None => runtime.registries().command(name),
        }) else {
            return Ok(None);
        };
        let (_, signal) = AbortHandle::new();
        let context =
            CommandContext::with_plugin_context(signal, runtime.plugins().command_context_parts());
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
                .map(|prompt| assemble_prompt(prompt, &tools, &self.env, registries))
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
                    assemble_prompt(prompt, &restored.active_tools, &self.env, registries)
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
                    service_tier: None,
                    thinking_display: None,
                    metadata_user_id: None,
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
            if let (Some(cost), StreamEvent::Done { usage, .. }) = (&model_cost, &mut event)
                && usage.cost.total_from_provider != Some(true)
            {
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
            .agent_settled(&RunId::next(), &signal, AgentSettledEvent { aborted })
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
                &self.env,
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
mod tests;
