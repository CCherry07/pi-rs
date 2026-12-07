//! Builder and plugin-source configuration for [`crate::PiRuntime`].

use std::sync::{Arc, RwLock};

use pi_agent::{Agent, AgentOptions};
use pi_core::Environment;
use pi_plugin::{Plugin, PluginContext, PrepareContext, ProviderPlugin};

use crate::generation::{RuntimeBlueprint, build_generation};
use crate::{CompletionRetryPolicy, PiRuntime, ResourceDiagnostic, RuntimeError, SystemPrompt};

pub(crate) type PluginFactory = Arc<dyn Fn() -> Result<Arc<dyn Plugin>, String> + Send + Sync>;
pub(crate) type ProviderPluginFactory =
    Arc<dyn Fn() -> Result<Arc<dyn ProviderPlugin>, String> + Send + Sync>;

pub(crate) type PluginPreparation =
    Arc<dyn Fn(&PrepareContext) -> Result<Option<Arc<dyn Plugin>>, String> + Send + Sync>;
pub(crate) type ProviderPluginPreparation =
    Arc<dyn Fn(&PrepareContext) -> Result<Option<Arc<dyn ProviderPlugin>>, String> + Send + Sync>;
#[cfg(feature = "ratatui")]
pub(crate) type TuiPluginPair = (Arc<dyn Plugin>, Arc<dyn pi_plugin::ratatui::TuiPlugin>);
#[cfg(feature = "ratatui")]
pub(crate) type TuiPluginFactory = Arc<dyn Fn() -> Result<TuiPluginPair, String> + Send + Sync>;
#[cfg(feature = "ratatui")]
pub(crate) type TuiPluginPreparation =
    Arc<dyn Fn(&PrepareContext) -> Result<Option<TuiPluginPair>, String> + Send + Sync>;

pub(crate) enum PreparedPluginEntry {
    Standard(Arc<dyn Plugin>),
    #[cfg(feature = "ratatui")]
    Tui(Arc<dyn Plugin>, Arc<dyn pi_plugin::ratatui::TuiPlugin>),
}

pub(crate) enum PluginSource {
    Pinned(Arc<dyn Plugin>),
    Factory(PluginFactory),
    Prepared(PluginPreparation),
    #[cfg(feature = "ratatui")]
    PinnedTui(Arc<dyn Plugin>, Arc<dyn pi_plugin::ratatui::TuiPlugin>),
    #[cfg(feature = "ratatui")]
    FactoryTui(TuiPluginFactory),
    #[cfg(feature = "ratatui")]
    PreparedTui(TuiPluginPreparation),
}

impl PluginSource {
    pub(crate) fn prepare(
        &self,
        context: &PrepareContext,
    ) -> Result<Option<PreparedPluginEntry>, String> {
        match self {
            Self::Pinned(plugin) => Ok(Some(PreparedPluginEntry::Standard(Arc::clone(plugin)))),
            Self::Factory(factory) => factory().map(|p| Some(PreparedPluginEntry::Standard(p))),
            Self::Prepared(factory) => {
                factory(context).map(|opt| opt.map(PreparedPluginEntry::Standard))
            }
            #[cfg(feature = "ratatui")]
            Self::PinnedTui(plugin, tui) => Ok(Some(PreparedPluginEntry::Tui(
                Arc::clone(plugin),
                Arc::clone(tui),
            ))),
            #[cfg(feature = "ratatui")]
            Self::FactoryTui(factory) => {
                factory().map(|(p, t)| Some(PreparedPluginEntry::Tui(p, t)))
            }
            #[cfg(feature = "ratatui")]
            Self::PreparedTui(factory) => {
                factory(context).map(|opt| opt.map(|(p, t)| PreparedPluginEntry::Tui(p, t)))
            }
        }
    }
}

pub(crate) enum ProviderPluginSource {
    Pinned(Arc<dyn ProviderPlugin>),
    Factory(ProviderPluginFactory),
    Prepared(ProviderPluginPreparation),
}

impl ProviderPluginSource {
    pub(crate) fn prepare(
        &self,
        context: &PrepareContext,
    ) -> Result<Option<Arc<dyn ProviderPlugin>>, String> {
        match self {
            Self::Pinned(plugin) => Ok(Some(Arc::clone(plugin))),
            Self::Factory(factory) => factory().map(Some),
            Self::Prepared(factory) => factory(context),
        }
    }
}

pub(crate) enum ToolSelection {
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
    env: Environment,
    system_prompt: Option<SystemPrompt>,
    supplemental_diagnostics: Vec<ResourceDiagnostic>,
    completion_retry_policy: Option<CompletionRetryPolicy>,
    plugin_context: Arc<dyn PluginContext>,
    execution_origin: pi_plugin::SessionExecutionOrigin,
    allowed_tools: Option<Vec<String>>,
    #[cfg(feature = "ratatui")]
    tui_overlay_launcher: pi_plugin::ratatui::TuiOverlayLauncher,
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
            env: Environment::empty(),
            system_prompt: None,
            supplemental_diagnostics: Vec::new(),
            completion_retry_policy: None,
            plugin_context: Arc::new(pi_plugin::UnavailablePluginContext),
            execution_origin: pi_plugin::SessionExecutionOrigin::User,
            allowed_tools: None,
            #[cfg(feature = "ratatui")]
            tui_overlay_launcher: pi_plugin::ratatui::TuiOverlayLauncher::unavailable(),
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
    pub fn try_plugin<F, P, E>(mut self, factory: F) -> Self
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
    pub fn try_plugin_arc<F, E>(mut self, factory: F) -> Self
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

    /// Prepares typed plugin configuration once per candidate generation using the
    /// generation's [`Environment`].
    pub fn prepare_plugin<P>(mut self, options: P::Options) -> Self
    where
        P: Plugin + 'static,
        P::Options: Clone,
    {
        self.plugin_sources
            .push(PluginSource::Prepared(Arc::new(move |context| {
                P::prepare(context, options.clone())
                    .map(|plugin| plugin.map(|plugin| Arc::new(plugin) as Arc<dyn Plugin>))
                    .map_err(|error| error.to_string())
            })));
        self
    }

    /// Type-erased preparation seam for adapters that need the generation [`PrepareContext`].
    pub fn prepare_plugin_with<F, E>(mut self, factory: F) -> Self
    where
        F: Fn(&PrepareContext) -> Result<Option<Arc<dyn Plugin>>, E> + Send + Sync + 'static,
        E: std::fmt::Display,
    {
        self.plugin_sources
            .push(PluginSource::Prepared(Arc::new(move |context| {
                factory(context).map_err(|error| error.to_string())
            })));
        self
    }

    /// Registers a pinned plugin that implements both [`Plugin`] and [`pi_plugin::ratatui::TuiPlugin`].
    #[cfg(feature = "ratatui")]
    pub fn tui_plugin<P>(mut self, plugin: P) -> Self
    where
        P: Plugin + pi_plugin::ratatui::TuiPlugin + 'static,
    {
        let shared = Arc::new(plugin);
        let core: Arc<dyn Plugin> = shared.clone();
        let tui: Arc<dyn pi_plugin::ratatui::TuiPlugin> = shared;
        self.plugin_sources.push(PluginSource::PinnedTui(core, tui));
        self
    }

    /// Registers a pre-paired `(Arc<dyn Plugin>, Arc<dyn TuiPlugin>)` (for example from a native `cdylib`).
    #[cfg(feature = "ratatui")]
    pub fn tui_plugin_pair(
        mut self,
        plugin: Arc<dyn Plugin>,
        tui: Arc<dyn pi_plugin::ratatui::TuiPlugin>,
    ) -> Self {
        self.plugin_sources
            .push(PluginSource::PinnedTui(plugin, tui));
        self
    }

    /// Registers a reusable factory producing a [`Plugin`] + [`pi_plugin::ratatui::TuiPlugin`] per generation.
    #[cfg(feature = "ratatui")]
    pub fn tui_plugin_factory<F, P>(mut self, factory: F) -> Self
    where
        F: Fn() -> P + Send + Sync + 'static,
        P: Plugin + pi_plugin::ratatui::TuiPlugin + 'static,
    {
        self.plugin_sources
            .push(PluginSource::FactoryTui(Arc::new(move || {
                let shared = Arc::new(factory());
                let core: Arc<dyn Plugin> = shared.clone();
                let tui: Arc<dyn pi_plugin::ratatui::TuiPlugin> = shared;
                Ok((core, tui))
            })));
        self
    }

    /// Prepares a [`Plugin`] + [`pi_plugin::ratatui::TuiPlugin`] per generation using [`PrepareContext`].
    #[cfg(feature = "ratatui")]
    pub fn prepare_tui_plugin<P>(mut self, options: P::Options) -> Self
    where
        P: Plugin + pi_plugin::ratatui::TuiPlugin + 'static,
        P::Options: Clone,
    {
        self.plugin_sources
            .push(PluginSource::PreparedTui(Arc::new(move |context| {
                P::prepare(context, options.clone())
                    .map(|opt| {
                        opt.map(|plugin| {
                            let shared = Arc::new(plugin);
                            let core: Arc<dyn Plugin> = shared.clone();
                            let tui: Arc<dyn pi_plugin::ratatui::TuiPlugin> = shared;
                            (core, tui)
                        })
                    })
                    .map_err(|error| error.to_string())
            })));
        self
    }

    /// Type-erased preparation seam producing a paired `(Arc<dyn Plugin>, Arc<dyn TuiPlugin>)`.
    #[cfg(feature = "ratatui")]
    pub fn prepare_tui_plugin_with<F, E>(mut self, factory: F) -> Self
    where
        F: Fn(&PrepareContext) -> Result<Option<TuiPluginPair>, E> + Send + Sync + 'static,
        E: std::fmt::Display,
    {
        self.plugin_sources
            .push(PluginSource::PreparedTui(Arc::new(move |context| {
                factory(context).map_err(|error| error.to_string())
            })));
        self
    }

    /// Attaches the interactive [`pi_plugin::ratatui::TuiOverlayLauncher`] passed into every
    /// [`pi_plugin::ratatui::TuiPlugin::register_tui`] call across initial load and `/reload`.
    #[cfg(feature = "ratatui")]
    pub fn with_tui_overlay_launcher(
        mut self,
        launcher: pi_plugin::ratatui::TuiOverlayLauncher,
    ) -> Self {
        self.tui_overlay_launcher = launcher;
        self
    }

    pub fn provider(mut self, plugin: impl ProviderPlugin + 'static) -> Self {
        self.provider_plugin_sources
            .push(ProviderPluginSource::Pinned(Arc::new(plugin)));
        self
    }

    pub fn provider_arc(mut self, plugin: Arc<dyn ProviderPlugin>) -> Self {
        self.provider_plugin_sources
            .push(ProviderPluginSource::Pinned(plugin));
        self
    }

    /// Registers a reusable provider plugin factory. A fresh provider plugin
    /// instance is prepared for the initial generation and every reload.
    pub fn provider_factory<F, P>(mut self, factory: F) -> Self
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
    pub fn try_provider<F, P, E>(mut self, factory: F) -> Self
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
    pub fn try_provider_arc<F, E>(mut self, factory: F) -> Self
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

    /// Type-erased preparation seam for provider plugins that need the generation [`PrepareContext`].
    pub fn prepare_provider_with<F, E>(mut self, factory: F) -> Self
    where
        F: Fn(&PrepareContext) -> Result<Option<Arc<dyn ProviderPlugin>>, E>
            + Send
            + Sync
            + 'static,
        E: std::fmt::Display,
    {
        self.provider_plugin_sources
            .push(ProviderPluginSource::Prepared(Arc::new(move |context| {
                factory(context).map_err(|error| error.to_string())
            })));
        self
    }

    pub fn agent_options(mut self, options: AgentOptions) -> Self {
        self.agent_options = options;
        self
    }

    /// Resolves the initial active tool selection from all registered tools
    /// after plugin registration and before rendering the initial system prompt.
    ///
    /// Explicit selections in `agent_options.active_tools` remain the default
    /// for callers that do not request automatic selection.
    pub fn all_tools_active(mut self) -> Self {
        self.initial_tools = Some(ToolSelection::AllRegistered);
        self
    }

    /// Restores a previously persisted tool selection, dropping names that are
    /// no longer registered in this generation while keeping the saved order.
    pub fn restored_active_tools(mut self, tools: Vec<String>) -> Self {
        self.initial_tools = Some(ToolSelection::Restored(tools));
        self
    }

    /// Combines an explicit base tool selection with newly added tools that are
    /// registered in this generation, preserving base order and deduplicating.
    pub fn active_tools_with_restored_additions(
        mut self,
        tools: Vec<String>,
        additions: Vec<String>,
    ) -> Self {
        self.initial_tools =
            Some(ToolSelection::ExplicitWithRestoredAdditions { tools, additions });
        self
    }

    pub fn system_prompt(mut self, system_prompt: SystemPrompt) -> Self {
        self.system_prompt = Some(system_prompt);
        self
    }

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

    pub fn plugin_context(mut self, context: Arc<dyn PluginContext>) -> Self {
        self.plugin_context = context;
        self
    }

    /// Sets the immutable generation-scoped programmable [`Environment`].
    pub fn env(mut self, env: Environment) -> Self {
        self.env = env;
        self
    }

    pub fn build(mut self) -> Result<PiRuntime, RuntimeError> {
        let env = self.env;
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
            env: env.clone(),
            #[cfg(feature = "ratatui")]
            tui_overlay_launcher: self.tui_overlay_launcher,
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
            env,
            blueprint,
            generation: Arc::new(RwLock::new(generation)),
            reload_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }
}
