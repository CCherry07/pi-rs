use std::sync::Arc;

use async_trait::async_trait;
use pi_agent::{AgentOptions, QueueMode};
use pi_core::{Environment, ModelSelection, ThinkingBudgets, ThinkingLevel};
use pi_plugin::{Plugin, PluginContext, PresentationMode, ProviderPlugin};
use pi_runtime::{
    CompletionRetryPolicy, PiRuntime, PiRuntimeBuilder, ResourceDiagnostic, RuntimeError,
    SystemPrompt,
};
use pi_session::{
    AgentSessionOptions, InitialModelRequest, MultiSessionManager, PiPluginContext, PiSession,
    PluginContextBinding, PreparedSessionGeneration, RestoredToolSelection, SessionError,
    SessionGenerationFactory, SessionGenerationOverlay, SessionGenerationRequest,
    SessionRepository, SessionStore,
};

type PluginFactory = Arc<dyn Fn() -> Result<Arc<dyn Plugin>, String> + Send + Sync>;
type ProviderFactory = Arc<dyn Fn() -> Result<Arc<dyn ProviderPlugin>, String> + Send + Sync>;

/// A domain-neutral agent harness using the same managed sessions as the Coding product.
pub struct AgentHarness {
    sessions: MultiSessionManager,
}

/// Explicit composition for a domain. No tools or provider plugins are installed implicitly.
///
/// Owns the configuration and implements [`SessionGenerationFactory`] to rebuild plugins for
/// each session generation. [`Self::build`] transfers ownership to the harness's session manager;
/// applications can also pass the builder directly to [`MultiSessionManager::new`].
pub struct AgentHarnessBuilder {
    model: ModelSelection,
    system_prompt: SystemPrompt,
    env: Environment,
    thinking_level: ThinkingLevel,
    max_tool_iterations: Option<usize>,
    active_tools: Option<Vec<String>>,
    telemetry: pi_telemetry::TelemetryContext,
    session_options: AgentSessionOptions,
    plugins: Vec<PluginFactory>,
    providers: Vec<ProviderFactory>,
    session_repository: Option<Arc<dyn SessionRepository>>,
    binding: PluginContextBinding,
}

impl AgentHarness {
    /// Selects the model used for fresh sessions and the complete reusable base prompt.
    /// Saved sessions restore their model; a live model change survives reload.
    pub fn builder(model: ModelSelection, system_prompt: impl Into<String>) -> AgentHarnessBuilder {
        AgentHarnessBuilder {
            model,
            system_prompt: SystemPrompt::Final(system_prompt.into()),
            env: Environment::default(),
            thinking_level: ThinkingLevel::Off,
            max_tool_iterations: AgentOptions::default().max_tool_iterations,
            active_tools: None,
            telemetry: pi_telemetry::TelemetryContext::noop(),
            session_options: AgentSessionOptions::default(),
            plugins: Vec::new(),
            providers: Vec::new(),
            session_repository: None,
            binding: PluginContextBinding::new(),
        }
    }

    /// Wraps a custom dynamic [`SessionGenerationFactory`] (such as `pi-coding`'s
    /// async per-generation product factory) into an [`AgentHarness`].
    pub fn from_factory<F>(factory: F) -> Self
    where
        F: SessionGenerationFactory + 'static,
    {
        Self {
            sessions: MultiSessionManager::new(factory),
        }
    }

    /// Creates, resumes, forks, closes, and coordinates sessions through the shared manager.
    pub fn sessions(&self) -> &MultiSessionManager {
        &self.sessions
    }
}

impl AgentHarnessBuilder {
    /// Attaches generation-scoped domain environment metadata and typed extensions.
    pub fn env(mut self, env: Environment) -> Self {
        self.env = env;
        self
    }

    /// Supplies an exact prompt or a domain-owned factory using the runtime's existing
    /// generation preparation. Dynamic factories prepare once per generation; tool changes
    /// re-render those frozen inputs without reading resources again.
    pub fn system_prompt(mut self, prompt: SystemPrompt) -> Self {
        self.system_prompt = prompt;
        self
    }

    /// Registers a cloneable unified Agent/Session plugin rebuilt for every generation.
    pub fn plugin<P>(self, plugin: P) -> Self
    where
        P: Plugin + Clone + 'static,
    {
        self.plugin_factory(move || plugin.clone())
    }

    /// Each generation receives a fresh unified Agent/Session plugin instance.
    pub fn plugin_factory<F, P>(self, factory: F) -> Self
    where
        F: Fn() -> P + Send + Sync + 'static,
        P: Plugin + 'static,
    {
        self.try_plugin(move || Ok::<P, std::convert::Infallible>(factory()))
    }

    /// A failed factory leaves the live session generation intact.
    pub fn try_plugin<F, P, E>(self, factory: F) -> Self
    where
        F: Fn() -> Result<P, E> + Send + Sync + 'static,
        P: Plugin + 'static,
        E: std::fmt::Display,
    {
        self.try_plugin_arc(move || factory().map(|plugin| Arc::new(plugin) as Arc<dyn Plugin>))
    }

    /// Accepts type-erased plugins from an explicitly configured loader or adapter.
    pub fn try_plugin_arc<F, E>(mut self, factory: F) -> Self
    where
        F: Fn() -> Result<Arc<dyn Plugin>, E> + Send + Sync + 'static,
        E: std::fmt::Display,
    {
        self.plugins.push(Arc::new(move || {
            factory().map_err(|error| error.to_string())
        }));
        self
    }

    /// Provider implementations and catalogs keep their independent plugin contract.
    pub fn provider_factory<F, P>(self, factory: F) -> Self
    where
        F: Fn() -> P + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
    {
        self.try_provider(move || Ok::<P, std::convert::Infallible>(factory()))
    }

    pub fn try_provider<F, P, E>(self, factory: F) -> Self
    where
        F: Fn() -> Result<P, E> + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
        E: std::fmt::Display,
    {
        self.try_provider_arc(move || {
            factory().map(|plugin| Arc::new(plugin) as Arc<dyn ProviderPlugin>)
        })
    }

    pub fn try_provider_arc<F, E>(mut self, factory: F) -> Self
    where
        F: Fn() -> Result<Arc<dyn ProviderPlugin>, E> + Send + Sync + 'static,
        E: std::fmt::Display,
    {
        self.providers.push(Arc::new(move || {
            factory().map_err(|error| error.to_string())
        }));
        self
    }

    pub fn thinking_level(mut self, level: ThinkingLevel) -> Self {
        self.thinking_level = level;
        self
    }

    /// Overrides the core's tool-turn limit for every generation, including resumed sessions.
    /// None runs until the model finishes or the caller cancels; Some(0) permits no tool turns.
    pub fn max_tool_iterations(mut self, limit: Option<usize>) -> Self {
        self.max_tool_iterations = limit;
        self
    }

    /// Defaults to every tool registered by the supplied plugins. An explicit empty list
    /// disables all tools. Saved sessions retain their active selection when reopened.
    pub fn active_tools(mut self, mut tools: Vec<String>) -> Self {
        let mut seen = std::collections::HashSet::new();
        tools.retain(|tool| seen.insert(tool.clone()));
        self.active_tools = Some(tools);
        self
    }

    /// Supplies the shared session policies, including retry, context projection, and compaction.
    /// `initial_model` can explicitly override a saved model; otherwise resume uses the journal.
    pub fn session_options(mut self, options: AgentSessionOptions) -> Self {
        self.session_options = options;
        self
    }

    /// Attaches a structured telemetry context to every runtime generation constructed by this harness.
    pub fn telemetry(mut self, telemetry: pi_telemetry::TelemetryContext) -> Self {
        self.telemetry = telemetry;
        self
    }

    /// Attaches a [`SessionRepository`] so locator-based `open_session`, `resume_session`,
    /// and parent-session lookup resolve directly against that repository.
    pub fn session_repository<R>(mut self, repository: R) -> Self
    where
        R: SessionRepository + 'static,
    {
        self.session_repository = Some(Arc::new(repository));
        self
    }

    /// Assembly is lazy: factories run only when a session generation is prepared.
    /// Registration errors are returned from session creation, resume, or reload.
    pub fn build(self) -> AgentHarness {
        AgentHarness {
            sessions: MultiSessionManager::new(self),
        }
    }

    fn runtime(
        &self,
        request: &SessionGenerationRequest,
        context: Arc<PiPluginContext>,
    ) -> Result<PiRuntime, SessionError> {
        let model = request.reload_model.as_ref().unwrap_or(&self.model);
        let initial_tools = request
            .initial_state
            .as_ref()
            .map(|state| &state.active_tools)
            .or(self.active_tools.as_ref());
        let env = if let Some(header_metadata) = &request.header_metadata {
            self.env
                .to_builder()
                .metadata_object(header_metadata)
                .map_err(|error| SessionError::Runtime(error.to_string()))?
                .build()
        } else {
            self.env.clone()
        };
        let mut builder = PiRuntime::builder()
            .env(env)
            .plugin_context(context)
            .system_prompt(self.system_prompt.clone())
            .agent_options(AgentOptions {
                provider_id: model.provider.clone(),
                model_id: model.model_id.clone(),
                thinking_level: self.thinking_level,
                max_tool_iterations: self.max_tool_iterations,
                active_tools: initial_tools.cloned().unwrap_or_default(),
                telemetry: self.telemetry.clone(),
                ..AgentOptions::default()
            });
        if let Some(restored) = &request.restored_configuration {
            match &restored.active_tools {
                RestoredToolSelection::Selected(tools) => {
                    let mut tools = tools.clone();
                    tools.extend(self.session_options.additional_active_tools.iter().cloned());
                    builder = builder.restored_active_tools(tools);
                }
                RestoredToolSelection::RuntimeDefault => {
                    builder = match initial_tools {
                        Some(tools) => builder.active_tools_with_restored_additions(
                            tools.clone(),
                            self.session_options.additional_active_tools.clone(),
                        ),
                        // All registered tools already include registered additions.
                        None => builder.all_tools_active(),
                    };
                }
            }
        } else if initial_tools.is_none() {
            builder = builder.all_tools_active();
        }
        for factory in &self.plugins {
            let factory = Arc::clone(factory);
            builder = builder.try_plugin_arc(move || factory());
        }
        for factory in &self.providers {
            let factory = Arc::clone(factory);
            builder = builder.try_provider_arc(move || factory());
        }
        let runtime = request.generation_overlay.apply_to(builder).build()?;
        if !runtime.has_provider(&model.provider) {
            return Err(SessionError::Runtime(format!(
                "provider {} is not registered",
                model.provider
            )));
        }
        Ok(runtime)
    }
}

#[async_trait]
impl SessionGenerationFactory for AgentHarnessBuilder {
    fn session_registered(&self, session: &PiSession) {
        self.binding.bind(session.clone());
    }

    fn open_session_store(&self, locator: &str) -> Result<SessionStore, SessionError> {
        let Some(repository) = &self.session_repository else {
            return Err(SessionError::Runtime(format!(
                "no session repository configured on AgentHarness to open locator: {locator}"
            )));
        };
        repository.open(locator).map_err(Into::into)
    }

    fn normalize_storage_key(&self, locator: &str) -> String {
        self.session_repository.as_ref().map_or_else(
            || locator.to_string(),
            |repo| repo.normalize_locator(locator),
        )
    }

    fn resolve_parent_session_id(&self, locator: &str) -> Result<String, SessionError> {
        let Some(repository) = &self.session_repository else {
            return Err(SessionError::Runtime(format!(
                "no session repository configured on AgentHarness to resolve parent: {locator}"
            )));
        };
        Ok(repository.read_document(locator)?.header.id)
    }

    async fn prepare_generation(
        &self,
        request: SessionGenerationRequest,
    ) -> Result<PreparedSessionGeneration, SessionError> {
        let context = Arc::new(PiPluginContext::new(
            PresentationMode::Print,
            self.binding.clone(),
        ));
        let runtime = self.runtime(&request, context.clone())?;
        let mut options = self.session_options.clone();
        // Fresh sessions record the runtime's selected model immediately. Apply an explicit
        // options-level request before that header is prepared; reopen resolves it with the
        // saved model, and isolated sessions already supply their own initial selection.
        if request.restored_configuration.is_none()
            && request.initial_state.is_none()
            && options.initial_model != InitialModelRequest::default()
        {
            let selection = options
                .initial_model
                .clone()
                .select(&runtime)
                .map_err(|error| SessionError::Runtime(error.to_string()))?;
            options = options.initial_model_fallback_message(selection.fallback_message);
        }
        if let Some(model) = request.reload_model {
            options.initial_model =
                InitialModelRequest::default().requested(model.provider, model.model_id.as_str());
        }
        Ok(PreparedSessionGeneration::new(runtime, options)
            .bind_session(move |session| context.bind_generation_session(session)))
    }
}

#[cfg(feature = "catalog")]
impl pi_provider_catalog::ProviderPluginSink for AgentHarnessBuilder {
    fn register_provider<F, P>(self, factory: F) -> Self
    where
        F: Fn() -> P + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
    {
        self.provider_factory(factory)
    }

    fn try_register_provider<F, P, E>(self, factory: F) -> Self
    where
        F: Fn() -> Result<P, E> + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
        E: std::fmt::Display,
    {
        self.try_provider(factory)
    }
}

/// Candidate runtime generation builder used by dynamic [`SessionGenerationFactory`]
/// implementations (such as `pi-coding` or multi-tenant server hosts that resample
/// configuration asynchronously on each new session or `/reload`).
pub struct GenerationBuilder {
    inner: PiRuntimeBuilder,
    agent_options: AgentOptions,
}

impl GenerationBuilder {
    pub fn new(model: ModelSelection) -> Self {
        Self {
            inner: PiRuntime::builder(),
            agent_options: AgentOptions {
                provider_id: model.provider,
                model_id: model.model_id,
                ..AgentOptions::default()
            },
        }
    }

    pub fn env(mut self, env: Environment) -> Self {
        self.inner = self.inner.env(env);
        self
    }

    pub fn plugin<P>(mut self, plugin: P) -> Self
    where
        P: Plugin + Clone + 'static,
    {
        self.inner = self.inner.plugin_factory(move || plugin.clone());
        self
    }

    pub fn plugin_factory<F, P>(mut self, factory: F) -> Self
    where
        F: Fn() -> P + Send + Sync + 'static,
        P: Plugin + 'static,
    {
        self.inner = self.inner.plugin_factory(factory);
        self
    }

    pub fn try_plugin<F, P, E>(mut self, factory: F) -> Self
    where
        F: Fn() -> Result<P, E> + Send + Sync + 'static,
        P: Plugin + 'static,
        E: std::fmt::Display,
    {
        self.inner = self.inner.try_plugin(factory);
        self
    }

    pub fn try_plugin_arc<F, E>(mut self, factory: F) -> Self
    where
        F: Fn() -> Result<Arc<dyn Plugin>, E> + Send + Sync + 'static,
        E: std::fmt::Display,
    {
        self.inner = self.inner.try_plugin_arc(factory);
        self
    }

    pub fn provider_factory<F, P>(mut self, factory: F) -> Self
    where
        F: Fn() -> P + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
    {
        self.inner = self.inner.provider_factory(factory);
        self
    }

    pub fn try_provider<F, P, E>(mut self, factory: F) -> Self
    where
        F: Fn() -> Result<P, E> + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
        E: std::fmt::Display,
    {
        self.inner = self.inner.try_provider(factory);
        self
    }

    pub fn try_provider_arc<F, E>(mut self, factory: F) -> Self
    where
        F: Fn() -> Result<Arc<dyn ProviderPlugin>, E> + Send + Sync + 'static,
        E: std::fmt::Display,
    {
        self.inner = self.inner.try_provider_arc(factory);
        self
    }

    pub fn plugin_context(mut self, context: Arc<dyn PluginContext>) -> Self {
        self.inner = self.inner.plugin_context(context);
        self
    }

    pub fn system_prompt(mut self, prompt: SystemPrompt) -> Self {
        self.inner = self.inner.system_prompt(prompt);
        self
    }

    pub fn thinking_level(mut self, level: ThinkingLevel) -> Self {
        self.agent_options.thinking_level = level;
        self
    }

    pub fn thinking_budgets(mut self, budgets: impl Into<Option<ThinkingBudgets>>) -> Self {
        self.agent_options.thinking_budgets = budgets.into();
        self
    }

    pub fn block_images(mut self, block: bool) -> Self {
        self.agent_options.block_images = block;
        self
    }

    pub fn active_tools(mut self, tools: Vec<String>) -> Self {
        self.agent_options.active_tools = tools;
        self
    }

    pub fn max_tool_iterations(mut self, limit: Option<usize>) -> Self {
        self.agent_options.max_tool_iterations = limit;
        self
    }

    pub fn queue_modes(mut self, steering: QueueMode, follow_up: QueueMode) -> Self {
        self.agent_options.steering_mode = steering;
        self.agent_options.follow_up_mode = follow_up;
        self
    }

    pub fn telemetry(mut self, telemetry: pi_telemetry::TelemetryContext) -> Self {
        self.agent_options.telemetry = telemetry;
        self
    }

    pub fn supplemental_diagnostics(mut self, diagnostics: Vec<ResourceDiagnostic>) -> Self {
        self.inner = self.inner.supplemental_diagnostics(diagnostics);
        self
    }

    pub fn completion_retry_policy(mut self, policy: CompletionRetryPolicy) -> Self {
        self.inner = self.inner.completion_retry_policy(policy);
        self
    }

    pub fn apply_overlay(mut self, overlay: &SessionGenerationOverlay) -> Self {
        self.inner = overlay.apply_to(self.inner);
        self
    }

    pub fn map_runtime_builder<F>(mut self, f: F) -> Self
    where
        F: FnOnce(PiRuntimeBuilder) -> PiRuntimeBuilder,
    {
        self.inner = f(self.inner);
        self
    }

    pub fn build(self) -> Result<PiRuntime, RuntimeError> {
        self.inner.agent_options(self.agent_options).build()
    }
}

#[cfg(feature = "catalog")]
impl pi_provider_catalog::ProviderPluginSink for GenerationBuilder {
    fn register_provider<F, P>(self, factory: F) -> Self
    where
        F: Fn() -> P + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
    {
        self.provider_factory(factory)
    }

    fn try_register_provider<F, P, E>(self, factory: F) -> Self
    where
        F: Fn() -> Result<P, E> + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
        E: std::fmt::Display,
    {
        self.try_provider(factory)
    }
}
