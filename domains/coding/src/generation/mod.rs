//! Complete product-generation preparation and its staged activation transaction.

mod activation;
mod composition;
mod inventory;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use pi::SubagentRuntime;
use pi::providers::catalog::{
    BuiltinProviderSet, DynamicProviderCandidate, DynamicProviderOverlay, DynamicProviderSeed,
};
use pi::runtime::{DiagnosticKind, ResourceDiagnostic};
use pi::session::{
    AgentSession, AllocatedSessionTarget, LiveRuntimeScopeId, NewSessionAllocationRequest,
    PiPluginContext, PiSession, PluginContextBinding, PluginMcpMutationAccess,
    PluginProviderMutationAccess, PluginUiBridge, PreparedSessionGeneration, SessionError,
    SessionGenerationFactory, SessionGenerationRequest, SessionPersistenceConfig,
    SessionPersistenceSnapshot, SessionRuntimeInventory, SessionStartReason, SessionStore,
    default_allocate_new_session, validate_initial_model_scope,
};
use pi_js_package_manager::PackageManager as JsPackageManager;
use pi_js_plugin::{
    JsGenerationRequest, JsPluginGeneration, JsPluginHost, JsResourceDiscoverReason,
};
use pi_plugin::{PluginContext, PresentationMode};
use pi_plugin_manager::loader::{NativePluginLoader, NativePluginLoaderOptions};
use pi_plugin_mcp_session::{DynamicMcpCandidate, DynamicMcpRegistry, McpSessionCache};
use pi_session_jsonl::{JsonlJournalBackend, JsonlSessionRepo, NewSessionTarget};
use pi_settings::{SettingsContext, SettingsManager};

use crate::auth::{CodingProviderAuthAccess, JsOAuthCredentialSource};
use crate::host::disk_bridge::{
    CodingMcpInput, load_coding_workspace_for_generation, load_provider_catalog_config,
    persist_refreshed_catalog_caches, prepare_coding_mcp,
};
use crate::host::settings::{
    CodingSessionSettings, GenerationSettings, initial_model_request, session_options,
};
use crate::host::{FeaturesPlugin, ProjectTrustService};
use crate::{Config, read_stored_credential};

use activation::{BaseToolSelectionScopes, PreparedProductActivation, prepare_native_packages};
use composition::{
    GenerationComponents, RuntimeBuildInput, RuntimeBuildOutcome, additional_active_tools,
    prepare_memory,
};
use inventory::{configured_native_plugin_ids, javascript_inventory_labels};

type SessionBinding = Arc<dyn Fn(&Arc<AgentSession>) + Send + Sync>;

#[derive(Clone)]
pub struct ProductSessionFactory {
    config: Config,
    project_trust: ProjectTrustService,
    settings: SettingsManager,
    js_plugin_host: Option<Arc<dyn JsPluginHost>>,
    plugin_context_binding: PluginContextBinding,
    plugin_ui_bridge: Option<Arc<dyn PluginUiBridge>>,
    mcp_oauth_host: Option<Arc<dyn pi_plugin_mcp::McpOAuthHost>>,
    mcp_auth: pi_plugin_mcp::McpClientAuth,
    mcp_sessions: McpSessionCache,
    guest_mcp_auth: pi_plugin_mcp::McpClientAuth,
    guest_mcp_sessions: McpSessionCache,
    session_bindings: Vec<SessionBinding>,
    presentation_mode: PresentationMode,
    dynamic_providers: DynamicProviderOverlay,
    dynamic_mcp: DynamicMcpRegistry,
    base_tool_scopes: BaseToolSelectionScopes,
    subagents: SubagentRuntime,
    daemon_native_only: bool,
    guest_oncall_sandbox: bool,
    js_fallback_warned: Arc<AtomicBool>,
    #[cfg(feature = "ratatui")]
    tui_overlay_launcher: pi_plugin::ratatui::TuiOverlayLauncher,
}

impl ProductSessionFactory {
    pub fn new(
        config: Config,
        project_trust: ProjectTrustService,
        settings: SettingsManager,
    ) -> Self {
        let mcp_auth = crate::mcp_client_auth(&config.agent_dir);
        Self {
            config,
            project_trust,
            settings,
            js_plugin_host: None,
            plugin_context_binding: PluginContextBinding::new(),
            plugin_ui_bridge: None,
            mcp_oauth_host: None,
            mcp_auth,
            mcp_sessions: McpSessionCache::default(),
            guest_mcp_auth: pi_plugin_mcp::McpClientAuth::default(),
            guest_mcp_sessions: McpSessionCache::default(),
            session_bindings: Vec::new(),
            presentation_mode: PresentationMode::Print,
            dynamic_providers: DynamicProviderOverlay::default(),
            dynamic_mcp: DynamicMcpRegistry::default(),
            base_tool_scopes: BaseToolSelectionScopes::default(),
            subagents: SubagentRuntime::default(),
            daemon_native_only: false,
            guest_oncall_sandbox: false,
            js_fallback_warned: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "ratatui")]
            tui_overlay_launcher: pi_plugin::ratatui::TuiOverlayLauncher::unavailable(),
        }
    }

    /// Configures this factory for native-only daemon hosting: when JavaScript extensions
    /// are configured without an embedded [`JsPluginHost`], skips JavaScript extension
    /// execution with a one-time startup diagnostic warning instead of failing session creation.
    pub fn with_daemon_native_only(mut self, enabled: bool) -> Self {
        self.daemon_native_only = enabled;
        self
    }

    pub(crate) fn with_daemon_guest_oncall_sandbox(mut self, enabled: bool) -> Self {
        self.guest_oncall_sandbox = enabled;
        if enabled {
            self.mcp_auth = pi_plugin_mcp::McpClientAuth::default();
            self.mcp_sessions = McpSessionCache::default();
            self.mcp_oauth_host = None;
        }
        self
    }

    pub fn with_mcp_oauth_host(mut self, host: Arc<dyn pi_plugin_mcp::McpOAuthHost>) -> Self {
        if !self.guest_oncall_sandbox {
            self.mcp_oauth_host = Some(host);
        }
        self
    }

    pub fn with_js_plugin_host(mut self, host: Arc<dyn JsPluginHost>) -> Self {
        self.js_plugin_host = Some(host);
        self
    }

    pub fn with_plugin_context(
        mut self,
        mode: PresentationMode,
        session_binding: PluginContextBinding,
    ) -> Self {
        self.presentation_mode = mode;
        self.plugin_context_binding = session_binding;
        self
    }

    /// Bind frontend observers to every prepared generation before session_start.
    /// Core plugin capabilities are already bound; activation/rollback stays owned
    /// by the existing session-generation transaction.
    pub fn with_session_binding(
        mut self,
        binding: impl Fn(&Arc<AgentSession>) + Send + Sync + 'static,
    ) -> Self {
        self.session_bindings.push(Arc::new(binding));
        self
    }

    pub fn with_plugin_ui_bridge(mut self, bridge: Arc<dyn PluginUiBridge>) -> Self {
        self.plugin_ui_bridge = Some(bridge);
        self
    }

    #[cfg(feature = "ratatui")]
    pub fn with_tui_overlay_launcher(
        mut self,
        launcher: pi_plugin::ratatui::TuiOverlayLauncher,
    ) -> Self {
        self.tui_overlay_launcher = launcher;
        self
    }
}

struct PreparedJavaScriptPhase {
    generation: Option<JsPluginGeneration>,
    extension_labels: Vec<String>,
    extension_mcp_servers: Vec<pi_plugin_mcp::McpExtensionServerDefinition>,
    dynamic_mcp_candidate: Option<DynamicMcpCandidate>,
    dynamic_provider_candidate: Option<DynamicProviderCandidate>,
    oauth_sources: BTreeMap<pi_core::ProviderId, Arc<JsOAuthCredentialSource>>,
    explicit_api_keys: BTreeMap<pi_core::ProviderId, String>,
}

#[async_trait]
impl SessionGenerationFactory for ProductSessionFactory {
    fn session_registered(&self, session: &PiSession) {
        self.plugin_context_binding.bind(session.clone());
    }

    fn open_session_store(&self, locator: &str) -> Result<SessionStore, SessionError> {
        pi_session_jsonl::open_jsonl_handle(locator).map_err(SessionError::from)
    }

    fn normalize_storage_key(&self, locator: &str) -> String {
        pi_session_jsonl::comparable_path(std::path::Path::new(locator))
            .to_string_lossy()
            .into_owned()
    }

    fn resolve_parent_session_id(&self, locator: &str) -> Result<String, SessionError> {
        Ok(pi_session_jsonl::read_jsonl(locator)?.header.id)
    }

    async fn allocate_new_session(
        &self,
        request: NewSessionAllocationRequest<'_>,
    ) -> Result<AllocatedSessionTarget, SessionError> {
        let Some(requested) = request.requested_metadata else {
            return default_allocate_new_session(request);
        };
        let Some(workspace_value) = requested.get(pi_workspace::WORKSPACE_METADATA_KEY) else {
            return default_allocate_new_session(request);
        };
        let raw_workspace = serde_json::value::to_raw_value(workspace_value)
            .map_err(|error| SessionError::Runtime(error.to_string()))?;
        let target_spec = pi_workspace::decode_workspace_metadata_raw(&raw_workspace, None)
            .map_err(|error| SessionError::Runtime(error.to_string()))?;

        let metadata: Arc<serde_json::value::RawValue> =
            serde_json::value::to_raw_value(&serde_json::Value::Object(requested.clone()))
                .map(Arc::from)
                .map_err(|error| SessionError::Runtime(error.to_string()))?;
        let mut wire_fields = BTreeMap::new();
        wire_fields.insert(
            pi_workspace::WORKSPACE_WIRE_CWD_KEY.to_string(),
            pi_workspace::encode_wire_cwd(target_spec.cwd())
                .map_err(|error| SessionError::Runtime(error.to_string()))?,
        );

        let (target_preset, _) =
            pi_plugin_workspace::parse_workspace_preset_metadata(Some(metadata.as_ref()));
        let settings_context = crate::host::workspace_settings_context(
            &self.config.agent_dir,
            target_spec.cwd(),
            target_preset.as_deref(),
            false,
        );
        let target_settings = self.settings.load(&settings_context);
        let custom_session_dir =
            crate::host::resolve_configured_session_dir(&target_settings, target_spec.cwd());
        let repo = JsonlSessionRepo::new(self.config.agent_dir.join("sessions"));
        let allocate_target = || -> Result<NewSessionTarget, SessionError> {
            let target = if let Some(dir) = &custom_session_dir {
                JsonlSessionRepo::allocate_new_in_directory(dir, target_spec.cwd())?
            } else if let Some(preset) = target_preset.as_deref() {
                let bucket = pi_plugin_workspace::workspace_session_directory_name(preset);
                repo.allocate_new_in_bucket(&bucket, target_spec.cwd())?
            } else {
                repo.allocate_new(target_spec.cwd())?
            };
            Ok(target)
        };
        let (persistence, session_id) = match request.current_persistence {
            SessionPersistenceSnapshot::Backend(Some(spec)) if spec.session_file().is_none() => {
                (SessionPersistenceConfig::Backend(spec), None)
            }
            SessionPersistenceSnapshot::Backend(_) => {
                let target = allocate_target()?;
                (
                    SessionPersistenceConfig::Backend(JsonlJournalBackend::deferred_spec(
                        target.path,
                    )),
                    Some(target.id),
                )
            }
            SessionPersistenceSnapshot::Ephemeral => (SessionPersistenceConfig::Ephemeral, None),
        };

        Ok(AllocatedSessionTarget {
            persistence,
            session_id,
            metadata: Some(metadata),
            wire_fields,
        })
    }

    async fn prepare_generation(
        &self,
        request: SessionGenerationRequest,
    ) -> Result<PreparedSessionGeneration, SessionError> {
        let SessionGenerationRequest {
            storage_key: _,
            session_file: _,
            runtime_scope,
            reason,
            generation_overlay,
            initial_state,
            reload_model,
            reload_registered_tools,
            restored_configuration,
            header_metadata,
            header_wire_fields,
        } = request;

        let requested_workspace = pi_workspace::decode_workspace_from_header_parts(
            header_metadata.as_deref(),
            &header_wire_fields,
        )
        .map_err(|error| SessionError::Runtime(error.to_string()))?;
        let base_workspace = match requested_workspace {
            Some(spec) => spec.snapshot(),
            None => self.config.workspace.clone().unwrap_or_else(|| {
                pi_workspace::WorkspaceSpec::from_cwd(&self.config.cwd).snapshot()
            }),
        };

        let reloading = reason == SessionStartReason::Reload;
        let dynamic_provider_preparation = self.dynamic_providers.begin_preparation();
        let dynamic_mcp_preparation = self.dynamic_mcp.begin_preparation(runtime_scope);

        let mut config = self.config.clone();
        config.cwd = base_workspace.cwd().to_path_buf();
        config.workspace = Some(base_workspace);
        let (metadata_preset, metadata_confine) =
            pi_plugin_workspace::parse_workspace_preset_metadata(header_metadata.as_deref());
        let has_metadata_preset = metadata_preset.is_some();
        let allow_startup_workspace_overrides = !has_metadata_preset
            && matches!(
                reason,
                SessionStartReason::Startup | SessionStartReason::Reload
            )
            && config.cwd == self.config.cwd;
        config.workspace_preset = metadata_preset.or_else(|| {
            allow_startup_workspace_overrides
                .then(|| self.config.workspace_preset.clone())
                .flatten()
        });
        if !allow_startup_workspace_overrides {
            config.additional_dirs.clear();
        }
        if reloading {
            // Startup CLI selections must not overwrite later model changes.
            // Treat the settled live selection as explicit during reload so
            // intentionally unlisted provider models remain selectable too.
            config.requested_provider = reload_model
                .as_ref()
                .map(|model| model.provider.to_string());
            config.model = reload_model.map(|model| model.model_id.to_string());
        }

        let project_trusted = self
            .project_trust
            .resolve(&config.cwd)
            .await
            .map_err(|error| SessionError::Runtime(error.to_string()))?;
        if config.agent_dir.exists() {
            let _ = crate::host::sync_agent_schemas(&config.agent_dir);
        }
        let strict_workspace_preset = reason == SessionStartReason::Startup && !has_metadata_preset;
        let mut resolved_workspace = load_coding_workspace_for_generation(
            &config,
            strict_workspace_preset,
            metadata_confine || self.guest_oncall_sandbox,
        )
        .map_err(SessionError::Runtime)?;
        if self.guest_oncall_sandbox {
            resolved_workspace.confine_to_roots = true;
            resolved_workspace.preset_confine_to_roots = true;
        }
        let resolved_cwd = resolved_workspace.spec.cwd().to_path_buf();
        config.cwd = resolved_cwd.clone();
        config.workspace = Some(resolved_workspace.spec.clone().into());
        let settings_context = resolved_workspace.settings_context(project_trusted);
        let mut settings =
            GenerationSettings::load_with_context(&self.settings, &config, &settings_context);
        settings
            .diagnostics
            .extend(resolved_workspace.diagnostics.clone());
        let workspace_plugin = resolved_workspace.into_plugin();

        let execution_origin = generation_overlay.execution_origin();
        let js_phase = self
            .prepare_javascript_generation(
                &config,
                &settings_context,
                &mut settings,
                project_trusted,
                reloading,
                runtime_scope,
                execution_origin,
            )
            .await?;

        let (client_auth, oauth_host, session_cache) = if self.guest_oncall_sandbox {
            (&self.guest_mcp_auth, None, &self.guest_mcp_sessions)
        } else {
            (
                &self.mcp_auth,
                self.mcp_oauth_host.as_ref(),
                &self.mcp_sessions,
            )
        };

        let mcp_phase = prepare_coding_mcp(CodingMcpInput {
            config: &config,
            project_trusted,
            has_js_host: self.js_plugin_host.is_some(),
            shared_oncall_only: self.guest_oncall_sandbox,
            runtime_scope,
            generation_overlay: &generation_overlay,
            restored_configuration: restored_configuration.as_ref(),
            extension_servers: js_phase.extension_mcp_servers,
            client_auth,
            oauth_host,
            session_cache,
        })
        .await?;

        let memory = if self.guest_oncall_sandbox {
            None
        } else {
            prepare_memory(&config, &settings, project_trusted).map_err(SessionError::Runtime)?
        };
        let package_reconciliations = if config.offline {
            Vec::new()
        } else {
            prepare_native_packages(&config.cwd, &config.agent_dir, project_trusted).await?
        };
        let mut native_options = NativePluginLoaderOptions::new(&config.cwd, &config.agent_dir);
        native_options.project_trusted = project_trusted;
        native_options.explicit_paths = config.native_plugins.clone();
        let native_plugins = NativePluginLoader::new(native_options)
            .discover()
            .map_err(|error| SessionError::Runtime(error.to_string()))?;
        let configured_native_plugins =
            configured_native_plugin_ids(&package_reconciliations, &native_plugins);

        let plugin_context = self.build_plugin_context(
            &config,
            &settings,
            runtime_scope,
            execution_origin,
            js_phase.oauth_sources,
            js_phase.explicit_api_keys,
        );
        let context_access: Arc<dyn PluginContext> = plugin_context.clone();

        let components = GenerationComponents {
            features: FeaturesPlugin::new(self.settings.clone(), settings_context, config.features),
            workspace_plugin,
            native: &native_plugins,
            javascript: js_phase.generation.as_ref(),
            mcp: mcp_phase.plugin.as_ref(),
            memory: memory.as_ref(),
            subagents: &self.subagents,
        };
        let (telemetry_override, telemetry_gate, telemetry_context) = prepare_telemetry(&config);

        let dynamic_provider_candidate = js_phase.dynamic_provider_candidate;
        let catalog_config = load_provider_catalog_config(&config, &settings.values);
        let base_tool_lease = self.base_tool_scopes.lease(runtime_scope);
        let built_runtime = match BuiltinProviderSet::prepare_with_catalog(
            &catalog_config,
            dynamic_provider_candidate.as_ref(),
        )
        .await
        .and_then(|(builtin_providers, catalog_diagnostics)| {
            persist_refreshed_catalog_caches(&config.agent_dir, &builtin_providers);
            settings.diagnostics.extend(catalog_diagnostics);
            components.build_runtime(RuntimeBuildInput {
                config: &config,
                settings: &settings,
                catalog_config: &catalog_config,
                project_trusted,
                context: context_access,
                overlay: &generation_overlay,
                dynamic_providers: dynamic_provider_candidate.as_ref(),
                builtin_providers,
                telemetry: telemetry_context,
                base_tool_lease: Some(base_tool_lease),
                guest_oncall_sandbox: self.guest_oncall_sandbox,
                #[cfg(feature = "ratatui")]
                tui_overlay_launcher: self.tui_overlay_launcher.clone(),
            })
        })
        .map_err(SessionError::from)
        .and_then(|built| {
            if let Some(initial_state) = &initial_state {
                validate_initial_model_scope(
                    &initial_state.model,
                    initial_state.model_source,
                    settings.values.enabled_models.as_deref(),
                    &built.runtime.available_models(),
                )?;
            }
            Ok(built)
        }) {
            Ok(built) => built,
            Err(error) => {
                if let Some(candidate) = &dynamic_provider_candidate {
                    self.dynamic_providers.reject(candidate);
                }
                return Err(error);
            }
        };

        let RuntimeBuildOutcome {
            runtime,
            resolved_base_tools,
            initial_model_fallback_message,
            context_files,
            skills,
            prompts,
            diagnostics,
        } = built_runtime;
        let base_tool_candidate = self
            .base_tool_scopes
            .candidate(runtime_scope, resolved_base_tools);
        let reload_added_base_tools = base_tool_candidate.added_on_reload(reloading);
        let theme_paths = settings
            .theme_paths
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>();
        let mut session_options = session_options(
            &settings.values,
            initial_model_request(
                config.requested_provider.as_deref(),
                config.model.as_deref(),
                &settings.values,
            ),
            &resolved_cwd,
        )
        .initial_model_fallback_message(initial_model_fallback_message)
        .settings_writer(Arc::new(CodingSessionSettings(self.settings.clone())))
        .additional_active_tools(additional_active_tools(
            &runtime,
            reload_registered_tools.as_deref(),
            &reload_added_base_tools,
        ))
        .tool_selection_availability(mcp_phase.tool_selection)
        .runtime_inventory(
            SessionRuntimeInventory::new(js_phase.extension_labels, configured_native_plugins)
                .with_context_files(context_files)
                .with_skills(skills)
                .with_prompts(prompts)
                .with_theme_paths(theme_paths)
                .with_diagnostics(diagnostics),
        );
        session_options.header_wire_fields.insert(
            pi_workspace::WORKSPACE_WIRE_CWD_KEY.to_string(),
            pi_workspace::encode_wire_cwd(&resolved_cwd)
                .map_err(|error| SessionError::Runtime(error.to_string()))?,
        );
        session_options.generation_freshness = mcp_phase.freshness;

        let activation = PreparedProductActivation {
            dynamic_providers: self.dynamic_providers.clone(),
            dynamic_provider_candidate,
            dynamic_provider_preparation,
            dynamic_mcp_candidate: js_phase.dynamic_mcp_candidate,
            dynamic_mcp_preparation,
            base_tool_candidate,
            package_reconciliations,
        };
        let bindings = self.session_bindings.clone();
        let selection_binding = mcp_phase.selection_binding;
        Ok(PreparedSessionGeneration::new(runtime, session_options)
            .bind_session(move |session| {
                if let Some(gate) = &telemetry_gate
                    && (session.history().is_persistent() || telemetry_override == Some(true))
                {
                    gate.set_enabled(true);
                }
                selection_binding.bind(&session);
                plugin_context.bind_generation_session(session.clone());
                for binding in bindings {
                    binding(&session);
                }
            })
            .with_activation(activation))
    }
}

impl ProductSessionFactory {
    #[allow(clippy::too_many_arguments)]
    async fn prepare_javascript_generation(
        &self,
        config: &Config,
        settings_context: &SettingsContext,
        settings: &mut GenerationSettings,
        project_trusted: bool,
        reloading: bool,
        runtime_scope: LiveRuntimeScopeId,
        execution_origin: pi_plugin::SessionExecutionOrigin,
    ) -> Result<PreparedJavaScriptPhase, SessionError> {
        let js_packages = JsPackageManager::with_settings_context(
            config.javascript_resolve_request(project_trusted),
            self.settings.clone(),
            settings_context.clone(),
        );
        // Native-only frontends must not silently omit extensions or install
        // packages before discovering that they cannot execute their code.
        if self.js_plugin_host.is_none() && js_packages.requires_javascript_host() {
            if self.daemon_native_only {
                if !self.js_fallback_warned.swap(true, Ordering::AcqRel) {
                    settings.diagnostics.push(ResourceDiagnostic::for_source(
                        DiagnosticKind::Warning,
                        "daemon-native-only",
                        "JavaScript extensions are configured, but the native daemon does not embed a JavaScript host; skipping JavaScript extensions",
                    ));
                }
                let mut explicit_api_keys = BTreeMap::new();
                if let Some(key) = config
                    .api_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|key| !key.is_empty())
                {
                    explicit_api_keys
                        .insert(pi_core::ProviderId::new(&config.provider), key.to_string());
                }
                return Ok(PreparedJavaScriptPhase {
                    generation: None,
                    extension_labels: Vec::new(),
                    extension_mcp_servers: Vec::new(),
                    dynamic_mcp_candidate: None,
                    dynamic_provider_candidate: None,
                    oauth_sources: BTreeMap::new(),
                    explicit_api_keys,
                });
            }
            return Err(SessionError::Runtime(
                "JavaScript extensions require a JavaScript host; this frontend is native-only"
                    .to_string(),
            ));
        }
        let js_resolution = js_packages
            .resolve()
            .await
            .map_err(|error| SessionError::Runtime(error.to_string()))?;
        settings
            .skill_paths
            .extend(js_resolution.skill_paths.iter().cloned());
        settings
            .js_skill_resources
            .extend(js_resolution.skill_resources.iter().cloned());
        settings
            .prompt_paths
            .extend(js_resolution.prompt_paths.iter().cloned());
        settings
            .js_prompt_resources
            .extend(js_resolution.prompt_resources.iter().cloned());
        settings
            .theme_paths
            .extend(js_resolution.theme_paths.iter().cloned());

        // Extension-owned MCP registrations are generation contributions, so JavaScript loading
        // must finish before the candidate MCP inventory is prepared. Runtime mutations are replayed
        // into the newly loaded extension registry before its manifest crosses the native boundary.
        let extension_paths = js_resolution
            .extension_paths
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>();
        let dynamic_mcp_candidate = self
            .js_plugin_host
            .as_ref()
            .map(|_| self.dynamic_mcp.candidate(runtime_scope, &extension_paths));

        let mut explicit_api_keys = BTreeMap::new();
        if let Some(key) = config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
        {
            explicit_api_keys.insert(pi_core::ProviderId::new(&config.provider), key.to_string());
        }

        let Some(host) = &self.js_plugin_host else {
            return Ok(PreparedJavaScriptPhase {
                generation: None,
                extension_labels: Vec::new(),
                extension_mcp_servers: Vec::new(),
                dynamic_mcp_candidate,
                dynamic_provider_candidate: None,
                oauth_sources: BTreeMap::new(),
                explicit_api_keys,
            });
        };

        let extension_labels = javascript_inventory_labels(&js_resolution.extension_identities);
        let workspace_json = config
            .workspace
            .as_ref()
            .map(|workspace| serde_json::to_value(workspace.spec()))
            .transpose()
            .map_err(|error| SessionError::Runtime(error.to_string()))?;
        let manifest = host
            .prepare_generation(JsGenerationRequest {
                project_trusted,
                agent_dir: config.agent_dir.display().to_string(),
                extension_paths,
                output_pad: settings.values.output_pad,
                show_images: settings.values.terminal.show_images,
                mode: match execution_origin {
                    pi_plugin::SessionExecutionOrigin::User => self.presentation_mode,
                    pi_plugin::SessionExecutionOrigin::Subagent => PresentationMode::Print,
                },
                cwd: config.cwd.display().to_string(),
                workspace: workspace_json,
                flag_values: config.extension_flag_values.clone(),
                mcp_server_mutations: dynamic_mcp_candidate
                    .as_ref()
                    .map(|candidate| candidate.mutations().to_vec())
                    .unwrap_or_default(),
                mcp_servers_changed: dynamic_mcp_candidate
                    .as_ref()
                    .is_some_and(DynamicMcpCandidate::has_changes),
                reason: if reloading {
                    JsResourceDiscoverReason::Reload
                } else {
                    JsResourceDiscoverReason::Startup
                },
                offline: config.offline,
                settings: settings.js_effective_settings(),
            })
            .await
            .map_err(|error| SessionError::Runtime(error.to_string()))?;

        settings.skill_paths.extend(
            manifest
                .discovered_resources
                .skill_paths
                .iter()
                .map(PathBuf::from),
        );
        settings.extension_skill_paths.extend(
            manifest
                .discovered_resources
                .skill_paths
                .iter()
                .map(PathBuf::from),
        );
        settings.prompt_paths.extend(
            manifest
                .discovered_resources
                .prompt_paths
                .iter()
                .map(PathBuf::from),
        );
        settings.extension_prompt_paths.extend(
            manifest
                .discovered_resources
                .prompt_paths
                .iter()
                .map(PathBuf::from),
        );
        settings.theme_paths.extend(
            manifest
                .discovered_resources
                .theme_paths
                .iter()
                .map(PathBuf::from),
        );
        for diagnostic in &manifest.diagnostics {
            settings.diagnostics.push(ResourceDiagnostic::for_path(
                DiagnosticKind::Warning,
                PathBuf::from(&diagnostic.path),
                diagnostic.message.clone(),
            ));
        }

        let extension_mcp_servers = manifest
            .mcp_server_registrations
            .iter()
            .map(|registration| {
                pi_plugin_mcp::McpExtensionServerDefinition::new(
                    registration.name.clone(),
                    registration.config.clone(),
                    registration.path.clone(),
                )
            })
            .collect::<Vec<_>>();

        // Materialize the JavaScript generation now so every later preparation failure drops its
        // lease and retires the host generation instead of leaking callbacks.
        let generation = JsPluginGeneration::prepare_with_host(manifest, Arc::clone(host))
            .map_err(|error| SessionError::Runtime(error.to_string()))?;
        let seeds = generation
            .provider_registrations()
            .iter()
            .map(|registration| {
                if registration.stream_simple_callback_id.is_some() {
                    DynamicProviderSeed::suppressed(&registration.name)
                } else {
                    DynamicProviderSeed::registered(&registration.name, registration.config.clone())
                }
            })
            .collect::<Vec<_>>();
        let mut candidate = self
            .dynamic_providers
            .candidate(&seeds)
            .map_err(SessionError::Runtime)?;
        let mut oauth_sources = BTreeMap::new();
        let callback_client = generation.provider_callback_client();
        for registration in generation.provider_registrations() {
            let provider_id = pi_core::ProviderId::new(&registration.name);
            if let Some(key) = registration
                .config
                .get("apiKey")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|key| !key.is_empty())
            {
                explicit_api_keys.insert(provider_id.clone(), key.to_string());
            }
            if let Some(oauth) = &registration.oauth {
                let source = Arc::new(JsOAuthCredentialSource {
                    agent_dir: config.agent_dir.clone(),
                    provider: registration.name.clone(),
                    client: callback_client.clone(),
                    oauth: oauth.clone(),
                });
                let available = read_stored_credential(&config.agent_dir, &registration.name)
                    .ok()
                    .flatten()
                    .is_some_and(|cred| cred.is_oauth() && cred.secret().is_some());
                generation.set_provider_credential_resolver(
                    provider_id.clone(),
                    source.clone(),
                    available,
                );
                candidate.set_oauth_source(provider_id.clone(), source.clone(), available);
                oauth_sources.insert(provider_id, source);
            }
        }

        Ok(PreparedJavaScriptPhase {
            generation: Some(generation),
            extension_labels,
            extension_mcp_servers,
            dynamic_mcp_candidate,
            dynamic_provider_candidate: Some(candidate),
            oauth_sources,
            explicit_api_keys,
        })
    }

    fn build_plugin_context(
        &self,
        config: &Config,
        settings: &GenerationSettings,
        runtime_scope: LiveRuntimeScopeId,
        execution_origin: pi_plugin::SessionExecutionOrigin,
        oauth_sources: BTreeMap<pi_core::ProviderId, Arc<JsOAuthCredentialSource>>,
        explicit_api_keys: BTreeMap<pi_core::ProviderId, String>,
    ) -> Arc<PiPluginContext> {
        let mutation_access: Arc<dyn PluginProviderMutationAccess> =
            Arc::new(self.dynamic_providers.clone());
        let mcp_mutation_access: Arc<dyn PluginMcpMutationAccess> =
            self.dynamic_mcp.scoped_access(runtime_scope);
        let presentation_mode = match execution_origin {
            pi_plugin::SessionExecutionOrigin::User => self.presentation_mode,
            pi_plugin::SessionExecutionOrigin::Subagent => PresentationMode::Print,
        };
        let plugin_context =
            PiPluginContext::new(presentation_mode, self.plugin_context_binding.clone())
                .with_model_scope(settings.values.enabled_models.clone().unwrap_or_default())
                .with_provider_mutations(mutation_access)
                .with_provider_auth(Arc::new(CodingProviderAuthAccess {
                    agent_dir: config.agent_dir.clone(),
                    oauth_sources,
                    explicit_api_keys,
                }))
                .with_mcp_mutations(mcp_mutation_access);
        let plugin_context = match (execution_origin, &self.plugin_ui_bridge) {
            (pi_plugin::SessionExecutionOrigin::User, Some(bridge)) => {
                plugin_context.with_ui_bridge(Arc::clone(bridge))
            }
            _ => plugin_context,
        };
        Arc::new(plugin_context)
    }
}

fn prepare_telemetry(
    config: &Config,
) -> (
    Option<bool>,
    Option<Arc<pi_telemetry::GatedTelemetrySink>>,
    pi_telemetry::TelemetryContext,
) {
    let telemetry_override = pi_telemetry::env_telemetry_log_override();
    let telemetry_gate = (telemetry_override != Some(false)).then(|| {
        let recorder = Arc::new(pi_telemetry::FlightRecorderSink::new(
            pi_telemetry::FlightRecorderConfig::new(config.agent_dir.join("logs")),
        ));
        pi_telemetry::GatedTelemetrySink::new(recorder, telemetry_override == Some(true))
    });
    let telemetry_context =
        telemetry_gate
            .as_ref()
            .map_or_else(pi_telemetry::TelemetryContext::noop, |gate| {
                let sink: Arc<dyn pi_telemetry::TelemetrySink> = Arc::clone(gate) as _;
                pi_telemetry::TelemetryContext::new(sink)
            });
    (telemetry_override, telemetry_gate, telemetry_context)
}
