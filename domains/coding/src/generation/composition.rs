//! First-party runtime composition and cross-plugin wiring for one candidate generation.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use pi::core::{ModelId, ProviderId};
use pi::plugin::{Plugin, PluginContext, PrepareContext, PrepareError};
use pi::prompts::{
    PromptTemplateDiagnosticCode, PromptTemplateLoaderOptions, PromptTemplateSourceKind,
    PromptTemplatesPlugin,
};
use pi::providers::catalog::{BuiltinProviderSet, DynamicProviderCandidate, ProviderCatalogConfig};
use pi::runtime::{CompletionRetryPolicy, PiRuntime, RuntimeError};
use pi::session::{SessionGenerationOverlay, StartupResourceDiagnostic, StartupResourceEntry};
use pi::skills::{SkillDiagnosticKind, SkillsPlugin};
use pi::subagents::{
    SubagentLoaderOptions, SubagentRuntime, SubagentSkillPromptProjector, SubagentsPlugin,
};
use pi::tool_images::ToolResultImageNormalizer;
use pi::{GenerationBuilder, ModelSelection};
use pi_js_plugin::JsPluginGeneration;
use pi_plugin_bash::{BashToolOptions, ConfiguredBashPlugin};
use pi_plugin_codemode::{CodemodeMode, CodemodeOptions, ConfiguredCodemodePlugin};
use pi_plugin_edit::EditPlugin;
use pi_plugin_find::FindPlugin;
use pi_plugin_grep::ConfiguredGrepPlugin;
use pi_plugin_hashline_edit::HashlineEditPlugin;
use pi_plugin_ls::LsPlugin;
use pi_plugin_manager::loader::NativePlugins;
use pi_plugin_memory_hermes::{HermesMemoryPlugin, managed_skill_roots};
use pi_plugin_models::ModelsPlugin;
use pi_plugin_powershell::PowerShellPlugin;
use pi_plugin_read::ConfiguredReadPlugin;
use pi_plugin_schedule::{ScheduleOptions, SchedulePlugin};
use pi_plugin_session_transfer::SessionTransferPlugin;
use pi_plugin_tool_search::ToolSearchPlugin;
use pi_plugin_workspace::WorkspacePlugin;
use pi_plugin_write::WritePlugin;

use crate::host::FeaturesPlugin;
use crate::host::settings::{
    GenerationSettings, initial_model_request, settings_queue_mode, settings_thinking_budgets,
    settings_thinking_level,
};
use crate::prompt::{CodingSystemPrompt, ResourceLoaderOptions};
use crate::{Config, Features, expand_tilde_path};

const CODING_IMAGE_NORMALIZER_ID: &str = "coding-tool-result-image-normalizer";

#[derive(Clone, Copy)]
enum DefaultToolActivation {
    Always,
    Inactive,
    Hashline,
    Subagents,
    Memory,
    Schedule,
}

impl DefaultToolActivation {
    fn is_active(self, features: Features, memory_enabled: bool) -> bool {
        match self {
            Self::Always => true,
            Self::Inactive => false,
            Self::Hashline => features.hashline,
            Self::Subagents => features.subagents,
            Self::Memory => memory_enabled,
            Self::Schedule => features.schedule,
        }
    }
}

const BUILTIN_TOOLS: [(&str, DefaultToolActivation); 20] = [
    ("read", DefaultToolActivation::Always),
    ("bash", DefaultToolActivation::Always),
    ("edit", DefaultToolActivation::Always),
    ("write", DefaultToolActivation::Always),
    ("powershell", DefaultToolActivation::Inactive),
    ("codemode", DefaultToolActivation::Inactive),
    ("tool_search", DefaultToolActivation::Inactive),
    ("grep", DefaultToolActivation::Inactive),
    ("find", DefaultToolActivation::Inactive),
    ("ls", DefaultToolActivation::Inactive),
    ("hashline_edit", DefaultToolActivation::Hashline),
    ("spawn_agent", DefaultToolActivation::Subagents),
    ("send_message", DefaultToolActivation::Subagents),
    ("followup_task", DefaultToolActivation::Subagents),
    ("wait_agent", DefaultToolActivation::Subagents),
    ("interrupt_agent", DefaultToolActivation::Subagents),
    ("list_agents", DefaultToolActivation::Subagents),
    ("memory", DefaultToolActivation::Memory),
    ("session_search", DefaultToolActivation::Memory),
    ("schedule", DefaultToolActivation::Schedule),
];

fn is_builtin_tool_name(name: &str) -> bool {
    BUILTIN_TOOLS.iter().any(|(builtin, _)| *builtin == name)
}

/// Borrowed, already-prepared components for unified runtime registration.
/// Configuration, runtime capabilities and activation guards are deliberately separate.
pub(super) struct GenerationComponents<'a> {
    pub features: FeaturesPlugin,
    pub workspace_plugin: WorkspacePlugin,
    pub native: &'a NativePlugins,
    pub javascript: Option<&'a JsPluginGeneration>,
    pub mcp: Option<&'a Arc<dyn Plugin>>,
    pub memory: Option<&'a Arc<HermesMemoryPlugin>>,
    pub subagents: &'a SubagentRuntime,
}

pub(super) struct RuntimeBuildInput<'a> {
    pub config: &'a Config,
    pub settings: &'a GenerationSettings,
    pub catalog_config: &'a ProviderCatalogConfig,
    pub project_trusted: bool,
    pub context: Arc<dyn PluginContext>,
    pub overlay: &'a SessionGenerationOverlay,
    pub dynamic_providers: Option<&'a DynamicProviderCandidate>,
    pub builtin_providers: BuiltinProviderSet,
    pub telemetry: pi_telemetry::TelemetryContext,
}

pub(super) struct RuntimeBuildOutcome {
    pub runtime: PiRuntime,
    pub initial_model_fallback_message: Option<String>,
    pub context_files: Vec<StartupResourceEntry>,
    pub skills: Vec<StartupResourceEntry>,
    pub prompts: Vec<StartupResourceEntry>,
    pub diagnostics: Vec<StartupResourceDiagnostic>,
}

fn infer_resource_scope(path: &Path, cwd: &Path, agent_dir: &Path) -> String {
    if path.starts_with(agent_dir) {
        "user".to_string()
    } else if path.starts_with(cwd) {
        "project".to_string()
    } else {
        "path".to_string()
    }
}

fn compact_file_label(path: &Path, cwd: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(cwd) {
        return rel.display().to_string();
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .map(ToString::to_string)
        .unwrap_or_else(|| path.display().to_string())
}

impl GenerationComponents<'_> {
    pub(super) fn build_runtime(
        &self,
        input: RuntimeBuildInput<'_>,
    ) -> Result<RuntimeBuildOutcome, RuntimeError> {
        let RuntimeBuildInput {
            config,
            settings,
            catalog_config,
            project_trusted,
            context,
            overlay,
            dynamic_providers,
            builtin_providers,
            telemetry,
        } = input;

        let features = config.effective_features(&settings.values);
        let memory_enabled = self.memory.is_some();
        let mut skill_activity_observer = None;
        let models_snapshot = builtin_providers.models_snapshot();
        let transport = builtin_providers.transport();
        let skill_options =
            crate::skills::runtime_skill_options(config, settings, project_trusted, memory_enabled);
        if features.skills && memory_enabled {
            skill_activity_observer = Some(pi_plugin_memory_hermes::curator::activity_observer(
                managed_skill_roots(&config.agent_dir, &config.cwd, project_trusted),
            ));
        }
        let mut prompt_template_options =
            PromptTemplateLoaderOptions::new(&config.cwd, &config.agent_dir);
        prompt_template_options.project_trusted = project_trusted;
        prompt_template_options
            .additional_paths
            .extend(settings.prompt_paths.iter().cloned());
        let mut subagent_options = SubagentLoaderOptions::new(&config.cwd, &config.agent_dir);
        subagent_options.project_trusted = project_trusted;

        let mut model_options = builtin_providers.model_options(catalog_config);
        if let Some(dynamic_providers) = dynamic_providers {
            for (provider, provider_config) in dynamic_providers.provider_configs() {
                model_options = model_options.extension_provider_config(provider, provider_config);
            }
            for (provider, (source, available)) in dynamic_providers.oauth_sources() {
                model_options = model_options.credential_source(
                    provider.clone(),
                    Arc::clone(source),
                    *available,
                );
            }
        }
        let bash_options = BashToolOptions::new(
            settings.values.shell_path.as_deref().map(expand_tilde_path),
            settings.values.shell_command_prefix.clone(),
        );

        let initial_selection = ModelSelection::new(
            ProviderId::new(config.provider.clone()),
            ModelId::new(config.model.as_deref().unwrap_or(&config.fallback_model)),
        );
        let builder = GenerationBuilder::new(initial_selection)
            .plugin_factory(|| ToolSearchPlugin)
            .plugin_factory({
                let options = CodemodeOptions {
                    mode: match settings.values.codemode.mode {
                        pi_settings::CodemodeModeSetting::On => CodemodeMode::On,
                        pi_settings::CodemodeModeSetting::Only => CodemodeMode::Only,
                    },
                    inline_budget: settings.values.codemode.inline_budget,
                    docs_path: crate::prompt::documentation_root().join("docs/codemode.md"),
                    models: true,
                };
                move || ConfiguredCodemodePlugin::new(options.clone())
            })
            .plugin(self.features.clone())
            .supplemental_diagnostics(settings.diagnostics.clone())
            .completion_retry_policy(CompletionRetryPolicy {
                enabled: settings.values.retry.enabled,
                max_retries: settings.values.retry.max_retries,
                base_delay_ms: settings.values.retry.base_delay_ms,
            })
            .plugin_context(context);
        let builder = builtin_providers.register_providers(builder, catalog_config);
        let skill_prompt_projector = features
            .subagents
            .then(|| Arc::new(SubagentSkillPromptProjector::new(self.subagents.clone())));
        let mut builder = if let Some(snapshot) = models_snapshot {
            builder.provider_plugin_factory(move || snapshot.clone())
        } else {
            builder.try_provider_plugin_factory({
                let model_options = model_options.clone();
                let transport = Arc::clone(&transport);
                move || {
                    ModelsPlugin::load_with_transport(model_options.clone(), Arc::clone(&transport))
                }
            })
        };
        let captured_prompts: Arc<
            Mutex<(Vec<StartupResourceEntry>, Vec<StartupResourceDiagnostic>)>,
        > = Arc::new(Mutex::new((Vec::new(), Vec::new())));
        if features.prompt_templates {
            builder = builder.plugin_factory({
                let prompt_template_options = prompt_template_options.clone();
                let captured_prompts = Arc::clone(&captured_prompts);
                move || {
                    let plugin = PromptTemplatesPlugin::load(prompt_template_options.clone());
                    let entries = plugin
                        .templates()
                        .iter()
                        .map(|template| StartupResourceEntry {
                            scope: match template.source.kind {
                                PromptTemplateSourceKind::Project => "project".to_string(),
                                PromptTemplateSourceKind::User => "user".to_string(),
                                PromptTemplateSourceKind::Additional => "path".to_string(),
                            },
                            source: None,
                            name: format!("/{}", template.name),
                            path: template.file_path.display().to_string(),
                        })
                        .collect();
                    let diagnostics = plugin
                        .diagnostics()
                        .iter()
                        .map(|diag| StartupResourceDiagnostic {
                            category: if diag.code == PromptTemplateDiagnosticCode::Collision {
                                "Prompt conflicts".to_string()
                            } else {
                                "Prompt warnings".to_string()
                            },
                            message: diag.message.clone(),
                            winner: None,
                            loser: Some(diag.path.display().to_string()),
                        })
                        .collect();
                    if let Ok(mut guard) = captured_prompts.lock() {
                        *guard = (entries, diagnostics);
                    }
                    plugin
                }
            });
        }
        let captured_skills: Arc<
            Mutex<(Vec<StartupResourceEntry>, Vec<StartupResourceDiagnostic>)>,
        > = Arc::new(Mutex::new((Vec::new(), Vec::new())));
        if features.skills {
            builder = builder.plugin_factory({
                let skill_options = skill_options.clone();
                let skill_activity_observer = skill_activity_observer.clone();
                let captured_skills = Arc::clone(&captured_skills);
                let cwd = config.cwd.clone();
                let agent_dir = config.agent_dir.clone();
                move || {
                    let plugin = match &skill_prompt_projector {
                        Some(projector) => SkillsPlugin::load_with_prompt_projector(
                            skill_options.clone(),
                            projector.clone(),
                        ),
                        None => SkillsPlugin::load(skill_options.clone()),
                    };
                    let entries = plugin
                        .skills()
                        .iter()
                        .map(|skill| StartupResourceEntry {
                            scope: infer_resource_scope(&skill.file_path, &cwd, &agent_dir),
                            source: None,
                            name: skill.name.clone(),
                            path: skill.file_path.display().to_string(),
                        })
                        .collect();
                    let diagnostics = plugin
                        .diagnostics()
                        .iter()
                        .map(|diag| StartupResourceDiagnostic {
                            category: if diag.kind == SkillDiagnosticKind::Collision {
                                "Skill conflicts".to_string()
                            } else {
                                "Skill warnings".to_string()
                            },
                            message: diag.message.clone(),
                            winner: None,
                            loser: Some(diag.path.display().to_string()),
                        })
                        .collect();
                    if let Ok(mut guard) = captured_skills.lock() {
                        *guard = (entries, diagnostics);
                    }
                    plugin.with_activity_observer(skill_activity_observer.clone())
                }
            });
        }
        let builder = match self.memory {
            Some(memory) => {
                let plugin: Arc<dyn Plugin> = memory.clone();
                builder.try_plugin_arc_factory(move || Ok::<_, String>(Arc::clone(&plugin)))
            }
            None => builder,
        };
        let mut builder = builder;
        if features.subagents {
            builder = builder.try_plugin_factory({
                let subagents = self.subagents.clone();
                let subagent_options = subagent_options.clone();
                move || SubagentsPlugin::load(subagents.clone(), subagent_options.clone())
            });
        }
        if features.session_transfer {
            builder = builder.plugin_factory(SessionTransferPlugin::default);
        }
        if features.schedule {
            builder = builder.plugin_factory({
                let options = ScheduleOptions::new(&config.cwd, &config.agent_dir, project_trusted);
                move || SchedulePlugin::new(options.clone())
            });
        }
        let builder = builder
            .plugin_factory({
                let auto_resize_images = settings.values.images.auto_resize;
                move || {
                    ConfiguredReadPlugin::new(auto_resize_images).with_hashline(features.hashline)
                }
            })
            .plugin_factory(move || ConfiguredGrepPlugin::new(features.hashline))
            .plugin_factory(|| FindPlugin)
            .plugin_factory(|| LsPlugin)
            .plugin_factory(|| WritePlugin)
            .plugin_factory(|| EditPlugin)
            .plugin_factory(move || ConfiguredBashPlugin::new(bash_options.clone()))
            .plugin_factory(|| PowerShellPlugin);
        let builder = if features.hashline {
            builder.plugin_factory(|| HashlineEditPlugin)
        } else {
            builder
        };
        let mut builder = builder.map_runtime_builder(|inner| self.native.apply_runtime(inner));
        if let Some(plugin) = self.mcp {
            let plugin = Arc::clone(plugin);
            builder = builder.try_plugin_arc_factory(move || Ok::<_, String>(Arc::clone(&plugin)));
        }
        if let Some(js_generation) = self.javascript {
            for plugin in js_generation.plugins() {
                builder = builder.try_plugin_arc_factory({
                    let plugin = Arc::clone(&plugin);
                    move || Ok::<_, String>(Arc::clone(&plugin))
                });
            }
            for plugin in js_generation.provider_plugins() {
                builder = builder.try_provider_plugin_arc_factory({
                    let plugin = Arc::clone(&plugin);
                    move || Ok::<_, String>(Arc::clone(&plugin))
                });
            }
        }
        builder = builder.apply_overlay(overlay);
        let workspace = config
            .workspace
            .clone()
            .unwrap_or_else(|| pi::core::WorkspaceSpec::from_cwd(&config.cwd).snapshot());
        builder = builder
            .environment(workspace)
            .plugin(self.workspace_plugin.clone())
            // Tool images are product policy, and normalization must observe the final result
            // after native, MCP, JavaScript, session-overlay, and workspace hooks have run.
            .plugin_factory({
                let auto_resize = settings.values.images.auto_resize;
                move || {
                    ToolResultImageNormalizer::new(auto_resize)
                        .with_plugin_id(CODING_IMAGE_NORMALIZER_ID)
                }
            });

        let mut resources = ResourceLoaderOptions::new(&config.cwd, &config.agent_dir);
        resources.project_trusted = project_trusted;
        resources.include_hermes_context = memory_enabled;

        let active_tools = if config.disable_tools {
            Vec::new()
        } else {
            BUILTIN_TOOLS
                .into_iter()
                .filter(|(_, activation)| activation.is_active(features, memory_enabled))
                .map(|(name, _)| name.to_string())
                .collect()
        };

        let runtime = builder
            .thinking_level(settings_thinking_level(
                config.thinking,
                settings.values.default_thinking_level,
            ))
            .thinking_budgets(settings_thinking_budgets(&settings.values))
            .block_images(settings.values.images.block_images)
            .active_tools(active_tools)
            .max_tool_iterations(None)
            .queue_modes(
                settings_queue_mode(settings.values.steering_mode),
                settings_queue_mode(settings.values.follow_up_mode),
            )
            .telemetry(telemetry)
            .system_prompt(
                CodingSystemPrompt::new(Default::default())
                    .resources(resources.clone())
                    .into(),
            )
            .build()?;

        resolve_active_tools(&runtime, config, settings)?;

        let selection = initial_model_request(
            config.requested_provider.as_deref(),
            config.model.as_deref(),
            &settings.values,
        )
        .select(&runtime)
        .map_err(|error| RuntimeError::Build(error.to_string()))?;

        let loaded_context = crate::prompt::resources::load_resources(&resources);
        let context_files = loaded_context
            .context_files
            .into_iter()
            .map(|file| StartupResourceEntry {
                scope: infer_resource_scope(&file.path, &config.cwd, &config.agent_dir),
                source: None,
                name: compact_file_label(&file.path, &config.cwd),
                path: file.path.display().to_string(),
            })
            .collect();
        let (prompts, mut diagnostics) = captured_prompts
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        let (skills, skill_diagnostics) = captured_skills
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        diagnostics.extend(skill_diagnostics);
        for diag in runtime.resource_diagnostics() {
            diagnostics.push(StartupResourceDiagnostic {
                category: "Resource warnings".to_string(),
                message: diag.message,
                winner: None,
                loser: (!diag.path.as_os_str().is_empty()).then(|| diag.path.display().to_string()),
            });
        }

        Ok(RuntimeBuildOutcome {
            runtime,
            initial_model_fallback_message: selection.fallback_message,
            context_files,
            skills,
            prompts,
            diagnostics,
        })
    }
}

fn resolve_active_tools(
    runtime: &PiRuntime,
    config: &Config,
    settings: &GenerationSettings,
) -> Result<(), RuntimeError> {
    let registered_tools = runtime
        .tool_specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect::<HashSet<_>>();
    let mut active_tools = if config.disable_tools {
        Vec::new()
    } else if let Some(selected) = &config.selected_tools {
        selected.clone()
    } else {
        settings
            .values
            .default_tools
            .as_ref()
            .map_or_else(|| runtime.active_tools(), |configured| configured.clone())
    };
    active_tools.retain(|tool| registered_tools.contains(tool));
    let mut seen = active_tools.iter().cloned().collect::<HashSet<_>>();
    if !config.disable_tools && config.selected_tools.is_none() {
        for spec in runtime.default_tool_specs() {
            if !is_builtin_tool_name(&spec.name) && seen.insert(spec.name.clone()) {
                active_tools.push(spec.name);
            }
        }
    }
    runtime.set_active_tools(active_tools)
}

/// Product extension activation policy; managed children retain their tool ceiling.
pub(super) fn additional_active_tools(
    runtime: &PiRuntime,
    reload_registered_tools: Option<&[String]>,
) -> Vec<String> {
    runtime
        .active_tools()
        .into_iter()
        .filter(|name| {
            runtime.execution_origin() == pi_plugin::SessionExecutionOrigin::User
                && (!is_builtin_tool_name(name)
                    || reload_registered_tools.is_some_and(|previous| !previous.contains(name)))
        })
        .collect()
}

/// Prepare once before cross-plugin wiring so memory and Skills share one
/// candidate's enablement decision. ProductSessionFactory calls this on every reload.
pub(super) fn prepare_memory(
    config: &Config,
    settings: &GenerationSettings,
    project_trusted: bool,
) -> Result<Option<Arc<HermesMemoryPlugin>>, String> {
    if !config.effective_features(&settings.values).memory {
        return Ok(None);
    }
    let workspace = config
        .workspace
        .clone()
        .unwrap_or_else(|| pi_core::WorkspaceSpec::from_cwd(&config.cwd).snapshot());
    let context = PrepareContext::new(workspace, &config.agent_dir, project_trusted);
    HermesMemoryPlugin::prepare(&context, Default::default())
        .map(|plugin| plugin.map(Arc::new))
        // Keep the product's existing memory diagnostics when adapting the
        // ordinary factory error, which otherwise adds a generic plugin prefix.
        .map_err(|error| match error {
            PrepareError::InvalidOptions(message) | PrepareError::Initialization(message) => {
                message
            }
        })
}
