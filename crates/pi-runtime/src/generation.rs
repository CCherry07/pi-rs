//! Immutable generation blueprint, assembly, and prompt rendering helpers.

use std::sync::{Arc, Mutex};

use pi_agent::AgentRuntime;
use pi_core::Environment;
use pi_plugin::{PluginContext, PluginContextEpoch, PrepareContext, RegistriesBuilder};

use crate::builder::{PluginSource, PreparedPluginEntry, ProviderPluginSource, ToolSelection};
use crate::{
    CompletionRetryPolicy, PreparedSystemPrompt, PromptContext, PromptOutput, ResourceDiagnostic,
    RuntimeError, SystemPrompt,
};

pub(crate) struct RuntimeBlueprint {
    pub(crate) plugin_sources: Vec<PluginSource>,
    pub(crate) provider_plugin_sources: Vec<ProviderPluginSource>,
    pub(crate) system_prompt: Option<SystemPrompt>,
    pub(crate) fallback_system_prompt: String,
    pub(crate) supplemental_diagnostics: Vec<ResourceDiagnostic>,
    pub(crate) completion_retry_policy: Option<CompletionRetryPolicy>,
    pub(crate) plugin_context: Arc<dyn PluginContext>,
    pub(crate) execution_origin: pi_plugin::SessionExecutionOrigin,
    pub(crate) allowed_tools: Option<Vec<String>>,
    pub(crate) env: Environment,
    #[cfg(feature = "ratatui")]
    pub(crate) tui_overlay_launcher: pi_plugin::ratatui::TuiOverlayLauncher,
}

pub(crate) struct RuntimeGeneration {
    pub(crate) discovery_prompt_dirty: std::sync::atomic::AtomicBool,
    pub(crate) agent: Arc<AgentRuntime>,
    pub(crate) prompt: Option<PreparedSystemPrompt>,
    pub(crate) prompt_options: Mutex<Option<Arc<serde_json::value::RawValue>>>,
    pub(crate) resource_diagnostics: Vec<ResourceDiagnostic>,
    pub(crate) plugin_context_epoch: PluginContextEpoch,
}

impl Drop for RuntimeGeneration {
    fn drop(&mut self) {
        self.plugin_context_epoch.retire();
    }
}

pub(crate) fn build_generation(
    blueprint: &RuntimeBlueprint,
    generation: u64,
    selection: ToolSelection,
) -> Result<(RuntimeGeneration, Vec<String>), RuntimeError> {
    let prepared_prompt = match &blueprint.system_prompt {
        Some(SystemPrompt::Dynamic(factory)) => Some(
            factory
                .prepare(&blueprint.env)
                .map_err(RuntimeError::Build)?,
        ),
        _ => None,
    };
    let mut diagnostics = blueprint.supplemental_diagnostics.clone();
    if let Some(prompt) = &prepared_prompt {
        diagnostics.extend(prompt.diagnostics.clone());
    }

    let prepare_context = PrepareContext::new(blueprint.env.clone());
    let mut plugins = Vec::with_capacity(blueprint.plugin_sources.len());
    #[cfg(feature = "ratatui")]
    let mut tui_plugins: Vec<(pi_core::PluginId, Arc<dyn pi_plugin::ratatui::TuiPlugin>)> =
        Vec::new();
    for (index, source) in blueprint.plugin_sources.iter().enumerate() {
        if let Some(entry) = source.prepare(&prepare_context).map_err(|message| {
            RuntimeError::Build(format!("plugin source {index} failed: {message}"))
        })? {
            match entry {
                PreparedPluginEntry::Standard(plugin) => plugins.push(plugin),
                #[cfg(feature = "ratatui")]
                PreparedPluginEntry::Tui(plugin, tui) => {
                    tui_plugins.push((plugin.id(), tui));
                    plugins.push(plugin);
                }
            }
        }
    }
    let mut provider_plugins = Vec::with_capacity(blueprint.provider_plugin_sources.len());
    for (index, source) in blueprint.provider_plugin_sources.iter().enumerate() {
        if let Some(plugin) = source.prepare(&prepare_context).map_err(|message| {
            RuntimeError::Build(format!("provider plugin source {index} failed: {message}"))
        })? {
            provider_plugins.push(plugin);
        }
    }
    let plugin_context_epoch =
        PluginContextEpoch::with_env(Arc::clone(&blueprint.plugin_context), blueprint.env.clone());
    #[allow(unused_mut)]
    let mut registries_builder = RegistriesBuilder::new();
    #[cfg(feature = "ratatui")]
    {
        let mut tui_builder = pi_plugin::ratatui::TuiRegistryBuilder::new();
        for (owner, tui_plugin) in tui_plugins {
            tui_builder
                .register_plugin(
                    owner,
                    tui_plugin.as_ref(),
                    blueprint.tui_overlay_launcher.clone(),
                )
                .map_err(|error| RuntimeError::Build(error.to_string()))?;
        }
        tui_builder.install_into(&mut registries_builder);
    }
    let (driver, provider_driver, registries) = registries_builder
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
        (_, Some(prompt)) => assemble_prompt(prompt, &active_tools, &blueprint.env, &registries)?,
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
                .with_prompt_resolver(
                    prepared_prompt.as_ref().map(|prompt| {
                        prompt.resolver(blueprint.env.clone(), Arc::clone(&registries))
                    }),
                ),
            ),
            prompt: prepared_prompt,
            prompt_options: Mutex::new(output.options),
            resource_diagnostics: diagnostics,
            plugin_context_epoch,
        },
        active_tools,
    ))
}

pub(crate) fn assemble_prompt(
    prompt: &PreparedSystemPrompt,
    active_tools: &[String],
    env: &Environment,
    registries: &pi_plugin::FrozenRegistries,
) -> Result<PromptOutput, RuntimeError> {
    let loadout = registries
        .prepare_tool_loadout(active_tools)
        .map_err(|error| RuntimeError::Build(error.to_string()))?;
    let available_tools = registries.all_tool_specs();
    prompt
        .render(PromptContext {
            env,
            selected_tools: active_tools,
            active_tools: &loadout.tools,
            available_tools: &available_tools,
            hidden_tools: &loadout.hidden_tools,
        })
        .map_err(RuntimeError::Build)
}
