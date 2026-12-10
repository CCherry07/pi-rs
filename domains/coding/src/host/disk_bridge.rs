//! Coding's imperative disk shell: loads `models.json`, `models-store.json`, `~/.codex`,
//! `auth.json`, `workspaces.json`, and `.pi/mcp.json` from disk and feeds
//! pure values/traits into the SDK.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pi::provider::{CredentialRepository, CredentialStore, process_env_lookup};
use pi::providers::catalog::{BuiltinProviderSet, ProviderCatalogConfig};
use pi::runtime::{DiagnosticKind, ResourceDiagnostic};
use pi::session::{
    LiveRuntimeScopeId, RestoredSessionConfiguration, SessionError, SessionGenerationOverlay,
};
use pi_plugin_mcp::{McpClientAuth, McpOAuthCredentialStore};
use pi_plugin_mcp_session::{
    McpSessionCache, McpToolSelectionBinding, PreparedMcpSessionGeneration, build_mcp_client_auth,
    filtered_restored_mcp_selection, programmatic_mcp_client_auth, supervise_mcp_library,
};
use pi_plugin_openai::CodexCredentials;
use pi_plugin_workspace::{
    NamedWorkspacePreset, WORKSPACES_FILE_NAME, WORKSPACES_SCHEMA_FILE_NAME, WorkspaceConfig,
    WorkspaceContextFile, WorkspacePlugin, WorkspaceRootEntry, WorkspacesDocument,
    build_workspace_spec, load_preset_settings, resolve_preset_cwd, resolve_preset_instructions,
    workspace_preset_metadata, workspaces_json_schema,
};
use pi_settings::SettingsValues;

use crate::auth::FileCredentialRepository;
use crate::host::settings::{codex_transport_options, provider_transport_config};
use crate::{Config, expand_tilde_path};

/// Loads `<agent_dir>` disk files and ambient host environment into a programmable
/// [`ProviderCatalogConfig`].
pub(crate) fn load_provider_catalog_config(
    config: &Config,
    settings: &SettingsValues,
) -> ProviderCatalogConfig {
    let env_lookup = process_env_lookup();
    let transport_config = provider_transport_config(settings).with_env_overrides(&env_lookup);
    let mut catalog = ProviderCatalogConfig::new(FileCredentialRepository::new(&config.agent_dir))
        .with_ambient_host_environment(env_lookup)
        .with_primary_provider(config.provider.clone())
        .with_primary_base_url(config.base_url.clone())
        .with_primary_api_key(config.api_key.clone())
        .with_codex_credentials(CodexCredentials::discover())
        .with_transport_config(transport_config)
        .with_codex_transport_options(codex_transport_options(settings))
        .with_http_proxy(settings.http_proxy.clone())
        .with_offline(config.offline);

    let models_path = config.agent_dir.join("models.json");
    match std::fs::read_to_string(&models_path) {
        Ok(content) => {
            catalog = catalog.with_models_document(models_path.display().to_string(), content);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            catalog = catalog.with_models_read_error(format!(
                "failed to read models.json at {}: {error}",
                models_path.display()
            ));
        }
    }

    catalog.with_radius_cached_all_models(load_radius_models_cache(&config.agent_dir))
}

/// Persists any live-refreshed Radius catalogs back into `<agent_dir>/models-store.json`.
pub(crate) fn persist_refreshed_catalog_caches(agent_dir: &Path, builtins: &BuiltinProviderSet) {
    if !builtins.refreshed_radius_all_models().is_empty() {
        for (provider_id, models) in builtins.refreshed_radius_all_models() {
            let _ = pi_plugin_gateways::radius::write_models_store_all_models(
                agent_dir,
                provider_id,
                models,
            );
        }
        return;
    }
    for (provider_id, models) in builtins.refreshed_radius_models() {
        let _ = pi_plugin_gateways::radius::write_models_store_chat_models(
            agent_dir,
            provider_id,
            models,
        );
    }
}

pub(crate) fn configured_radius_gateways_on_disk(agent_dir: &Path) -> BTreeMap<String, String> {
    let mut gateways = BTreeMap::from([(
        "radius".to_owned(),
        pi_plugin_gateways::radius::radius_gateway_url(),
    )]);
    if let Ok(models) = pi_plugin_models::ModelsPlugin::load(
        pi_plugin_models::ModelsPluginOptions::for_agent_dir(agent_dir),
    ) {
        for (id, _, base_url) in models.radius_oauth_providers() {
            gateways.insert(
                id.to_string(),
                pi_plugin_gateways::radius::gateway_from_base_url(&base_url),
            );
        }
    }
    gateways
}

fn load_radius_models_cache(agent_dir: &Path) -> BTreeMap<String, Vec<pi_core::AnyModelSpec>> {
    let mut cached = BTreeMap::new();
    for id in configured_radius_gateways_on_disk(agent_dir).into_keys() {
        if let Some(models) =
            pi_plugin_gateways::radius::read_models_store_all_models(agent_dir, &id)
        {
            cached.insert(id, models);
        }
    }
    cached
}

/// Supplies Coding's durable `<agent_dir>/mcp-auth.json` store and `<agent_dir>/auth.json`
/// provider credentials to MCP generations and CLI management commands.
pub fn mcp_client_auth(agent_dir: &Path) -> McpClientAuth {
    let dir = agent_dir.to_path_buf();
    build_mcp_client_auth(
        FileCredentialRepository::new(agent_dir),
        McpOAuthCredentialStore::new(agent_dir.join("mcp-auth.json")),
        Arc::new(move || configured_radius_gateways_on_disk(&dir)),
        Some(process_env_lookup()),
    )
}

pub(crate) struct CodingMcpInput<'a> {
    pub config: &'a Config,
    pub project_trusted: bool,
    pub has_js_host: bool,
    pub shared_oncall_only: bool,
    pub runtime_scope: LiveRuntimeScopeId,
    pub generation_overlay: &'a SessionGenerationOverlay,
    pub restored_configuration: Option<&'a RestoredSessionConfiguration>,
    pub extension_servers: Vec<pi_plugin_mcp::McpExtensionServerDefinition>,
    pub client_auth: &'a McpClientAuth,
    pub oauth_host: Option<&'a Arc<dyn pi_plugin_mcp::McpOAuthHost>>,
    pub session_cache: &'a McpSessionCache,
}

pub(crate) async fn prepare_coding_mcp(
    input: CodingMcpInput<'_>,
) -> Result<PreparedMcpSessionGeneration, SessionError> {
    let selection_binding = McpToolSelectionBinding::default();
    let register_mcp_management = !input.shared_oncall_only
        && (input.config.load_mcp_config || !input.extension_servers.is_empty());

    if !input.config.load_mcp_config && !input.has_js_host {
        return Ok(PreparedMcpSessionGeneration {
            plugin: None,
            freshness: None,
            tool_selection: BTreeMap::new(),
            selection_binding,
        });
    }

    let (selected, candidates) =
        filtered_restored_mcp_selection(input.restored_configuration, input.generation_overlay);

    let credentials: Arc<dyn CredentialRepository> = if input.shared_oncall_only {
        CredentialStore::new().into_repository()
    } else {
        FileCredentialRepository::new(&input.config.agent_dir)
    };
    let effective_client_auth = if input.shared_oncall_only {
        programmatic_mcp_client_auth(Arc::clone(&credentials))
    } else {
        input.client_auth.clone()
    };

    let mut library = pi_plugin_mcp::McpLibrary::new(
        &input.config.agent_dir,
        Some(&input.config.cwd),
        input.project_trusted,
    )
    .with_tool_search_registration(false)
    .with_command_values(true)
    .with_configured_servers(input.config.load_mcp_config)
    .with_shared_oncall_only(input.shared_oncall_only)
    .with_management_registration(register_mcp_management)
    .with_client_auth(effective_client_auth)
    .with_preserved_tool_selection(selected)
    .with_tool_selection_candidates(candidates)
    .with_tool_selection_reader(selection_binding.reader())
    .with_extension_servers(input.extension_servers)
    .map_err(SessionError::Runtime)?;

    if !input.shared_oncall_only
        && let Some(host) = input.oauth_host
    {
        library = library.with_oauth_host(host.clone());
    }

    supervise_mcp_library(
        library,
        credentials,
        input.runtime_scope,
        selection_binding,
        input.session_cache,
    )
    .await
}

/// Subdirectory under `<agent_dir>` containing local JSON Schema files for configuration editors.
pub const AGENT_SCHEMAS_DIR_NAME: &str = "schemas";

/// Idempotently materializes `<agent_dir>/schemas/{settings,workspaces}.schema.json`
/// so `<agent_dir>/settings.json`, `<cwd>/.pi/settings.json`, and `<agent_dir>/workspaces.json`
/// can reference local `$schema` paths offline.
pub fn sync_agent_schemas(agent_dir: &Path) -> std::io::Result<()> {
    let schemas_dir = agent_dir.join(AGENT_SCHEMAS_DIR_NAME);
    std::fs::create_dir_all(&schemas_dir)?;
    let artifacts = [
        (
            pi_settings::SETTINGS_SCHEMA_FILE_NAME,
            pi_settings::settings_json_schema(),
        ),
        (WORKSPACES_SCHEMA_FILE_NAME, workspaces_json_schema()),
    ];
    for (filename, schema) in artifacts {
        let mut rendered = serde_json::to_string_pretty(&schema)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        rendered.push('\n');
        let path = schemas_dir.join(filename);
        let unchanged = std::fs::read_to_string(&path)
            .ok()
            .is_some_and(|existing| existing == rendered);
        if !unchanged {
            std::fs::write(&path, rendered)?;
        }
    }
    Ok(())
}

/// Resolves the canonical workspace preset name (expanding `"default"`) and primary `cwd`
/// from `<agent_dir>/workspaces.json`.
pub fn resolve_workspace_preset(
    agent_dir: &Path,
    preset_name: &str,
) -> Result<(String, PathBuf), String> {
    let path = agent_dir.join(WORKSPACES_FILE_NAME);
    let document = WorkspacesDocument::load_file(&path)
        .map_err(|error| format!("{} ({error})", path.display()))?
        .ok_or_else(|| {
            format!(
                "workspace '{preset_name}' requested, but {} does not exist",
                path.display()
            )
        })?;
    let preset = document
        .resolve(preset_name)
        .map_err(|error| format!("{} ({error})", path.display()))?;
    let cwd = resolve_preset_cwd(preset, agent_dir).map_err(|error| error.to_string())?;
    Ok((preset.name.clone(), cwd))
}

/// Resolves the canonical workspace preset name (expanding `"default"`) from `<agent_dir>/workspaces.json`.
pub fn resolve_workspace_preset_name(
    agent_dir: &Path,
    preset_name: &str,
) -> Result<String, String> {
    let path = agent_dir.join(WORKSPACES_FILE_NAME);
    let document = WorkspacesDocument::load_file(&path)
        .map_err(|error| format!("{} ({error})", path.display()))?
        .ok_or_else(|| {
            format!(
                "workspace '{preset_name}' requested, but {} does not exist",
                path.display()
            )
        })?;
    let preset = document
        .resolve(preset_name)
        .map_err(|error| format!("{} ({error})", path.display()))?;
    Ok(preset.name.clone())
}

/// Resolves the canonical primary `cwd` of a named workspace in `<agent_dir>/workspaces.json`.
pub fn resolve_workspace_preset_cwd(
    agent_dir: &Path,
    preset_name: &str,
) -> Result<PathBuf, String> {
    resolve_workspace_preset(agent_dir, preset_name).map(|(_, cwd)| cwd)
}

/// Resolves the effective configured custom `sessionDir` (if any) from a settings snapshot:
/// workspace preset `settings.sessionDir` (relative paths resolved against `cwd`) takes priority
/// over global `settings.json` `sessionDir`.
pub fn resolve_configured_session_dir(
    snapshot: &pi_settings::SettingsSnapshot,
    cwd: &Path,
) -> Option<PathBuf> {
    if let Some(raw) = snapshot
        .workspace()
        .session_dir
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        let expanded = expand_tilde_path(raw);
        return Some(if expanded.is_absolute() {
            expanded
        } else {
            cwd.join(expanded)
        });
    }
    snapshot
        .global()
        .session_dir
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(expand_tilde_path)
}

/// Builds a [`pi_settings::SettingsContext`] including any inline `settings` overlay
/// from `workspace_preset` in `<agent_dir>/workspaces.json`.
pub fn workspace_settings_context(
    agent_dir: &Path,
    cwd: &Path,
    workspace_preset: Option<&str>,
    project_trusted: bool,
) -> pi_settings::SettingsContext {
    let context = pi_settings::SettingsContext::new(cwd, project_trusted);
    let Some(preset_name) = workspace_preset
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return context;
    };
    match load_preset_settings(agent_dir, preset_name) {
        Ok(Some(loaded)) => context.with_workspace_overlay(loaded.path, loaded.settings),
        Ok(None) | Err(_) => context
            .with_workspace_overlay(agent_dir.join(WORKSPACES_FILE_NAME), serde_json::Map::new()),
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedCodingWorkspace {
    pub spec: pi_workspace::WorkspaceSpec,
    pub confine_to_roots: bool,
    pub preset_confine_to_roots: bool,
    pub preset_settings: Option<pi_settings::WorkspaceSettingsOverlay>,
    pub active_workspace_name: Option<String>,
    pub active_workspace_description: Option<String>,
    pub workspace_instructions: Option<WorkspaceContextFile>,
    pub workspaces_file: Option<PathBuf>,
    pub configured_workspaces: Vec<NamedWorkspacePreset>,
    pub diagnostics: Vec<ResourceDiagnostic>,
}

impl ResolvedCodingWorkspace {
    pub fn into_plugin(self) -> WorkspacePlugin {
        let active_workspace_settings = self
            .preset_settings
            .as_ref()
            .map(|overlay| overlay.settings.clone());
        WorkspacePlugin::from_config(WorkspaceConfig {
            workspace: Some(self.spec),
            confine_to_roots: self.confine_to_roots,
            lazy_root_context_files: true,
            register_command: true,
            active_workspace_name: self.active_workspace_name,
            active_workspace_description: self.active_workspace_description,
            workspace_instructions: self.workspace_instructions,
            active_workspace_settings,
            workspaces_file: self.workspaces_file,
            configured_workspaces: self.configured_workspaces,
            ..WorkspaceConfig::default()
        })
    }

    /// Builds the generation [`pi_settings::SettingsContext`] including any inline preset `settings`.
    pub fn settings_context(&self, project_trusted: bool) -> pi_settings::SettingsContext {
        pi_settings::SettingsContext::new(self.spec.cwd(), project_trusted)
            .with_optional_workspace_overlay(self.preset_settings.clone())
    }

    /// Returns session header metadata recording the selected workspace preset, when active.
    pub fn session_metadata(&self) -> Option<serde_json::Map<String, serde_json::Value>> {
        let name = self.active_workspace_name.as_deref()?;
        Some(workspace_preset_metadata(
            name,
            self.preset_confine_to_roots,
        ))
    }
}

/// Loads `<agent_dir>/workspaces.json`, saved session roots,
/// and CLI `--add-dir` paths into a pure [`ResolvedCodingWorkspace`].
pub fn load_coding_workspace(config: &Config) -> Result<ResolvedCodingWorkspace, String> {
    load_coding_workspace_for_generation(config, true, false)
}

pub(crate) fn load_coding_workspace_for_generation(
    config: &Config,
    strict_preset: bool,
    saved_confine: bool,
) -> Result<ResolvedCodingWorkspace, String> {
    let mut diagnostics = Vec::new();
    let mut entries = Vec::new();
    let mut confine_to_roots = false;
    let mut preset_confine_to_roots = false;
    let mut preset_settings = None;
    let mut active_workspace_name = None;
    let mut active_workspace_description = None;
    let mut workspace_instructions = None;
    let mut workspaces_file = None;
    let mut configured_workspaces = Vec::new();

    if let Some(saved) = &config.workspace {
        for root in saved.roots() {
            if root.id != *saved.spec().primary_root_id() {
                let mut entry = WorkspaceRootEntry::new(root.name.clone(), root.path.clone());
                if let Some(description) = &root.description {
                    entry = entry.with_description(description.clone());
                }
                entries.push(entry);
            }
        }
    }

    if config.load_workspace_config {
        let global_path = config.agent_dir.join(WORKSPACES_FILE_NAME);
        workspaces_file = Some(global_path.clone());
        let requested_preset = config
            .workspace_preset
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());

        match WorkspacesDocument::load_file(&global_path) {
            Ok(Some(doc)) => {
                configured_workspaces = doc.workspaces().to_vec();
                if let Some(preset_name) = requested_preset {
                    match doc.resolve(preset_name) {
                        Ok(preset) => {
                            active_workspace_name = Some(preset.name.clone());
                            active_workspace_description = preset.description.clone();
                            let (resolved_instructions, instructions_warning) =
                                resolve_preset_instructions(preset, &config.agent_dir);
                            workspace_instructions = resolved_instructions;
                            if let Some((path, message)) = instructions_warning {
                                diagnostics.push(ResourceDiagnostic::for_path(
                                    DiagnosticKind::Warning,
                                    path,
                                    format!("failed to read workspace instructionsFile: {message}"),
                                ));
                            }
                            let preset_base = {
                                let expanded = expand_tilde_path(&preset.cwd.to_string_lossy());
                                if expanded.is_absolute() {
                                    expanded
                                } else {
                                    config.agent_dir.join(expanded)
                                }
                            };
                            preset_confine_to_roots = preset.confine_to_roots;
                            confine_to_roots |= preset.confine_to_roots;
                            preset_settings = Some(pi_settings::WorkspaceSettingsOverlay::new(
                                global_path.clone(),
                                preset.settings.clone().unwrap_or_default(),
                            ));
                            for root in &preset.roots {
                                let expanded = expand_tilde_path(&root.path.to_string_lossy());
                                let resolved = if expanded.is_absolute() {
                                    expanded
                                } else {
                                    preset_base.join(expanded)
                                };
                                entries.push(WorkspaceRootEntry {
                                    name: root.name.clone(),
                                    path: resolved,
                                    description: root.description.clone(),
                                });
                            }
                        }
                        Err(error) => {
                            if strict_preset {
                                return Err(format!("{} ({error})", global_path.display()));
                            }
                            preset_confine_to_roots = saved_confine;
                            confine_to_roots |= saved_confine;
                            preset_settings = Some(pi_settings::WorkspaceSettingsOverlay::new(
                                global_path.clone(),
                                serde_json::Map::new(),
                            ));
                            diagnostics.push(ResourceDiagnostic::for_path(
                                DiagnosticKind::Warning,
                                global_path.clone(),
                                error.to_string(),
                            ));
                        }
                    }
                }
            }
            Ok(None) => {
                if let Some(preset_name) = requested_preset {
                    if strict_preset {
                        return Err(format!(
                            "workspace '{preset_name}' requested, but {} does not exist",
                            global_path.display()
                        ));
                    }
                    preset_confine_to_roots = saved_confine;
                    confine_to_roots |= saved_confine;
                    preset_settings = Some(pi_settings::WorkspaceSettingsOverlay::new(
                        global_path.clone(),
                        serde_json::Map::new(),
                    ));
                    diagnostics.push(ResourceDiagnostic::for_path(
                        DiagnosticKind::Warning,
                        global_path.clone(),
                        format!(
                            "workspace '{preset_name}' not found because {} does not exist; retaining saved workspace",
                            global_path.display()
                        ),
                    ));
                }
            }
            Err(error) => {
                if requested_preset.is_some() && strict_preset {
                    return Err(format!("{} ({error})", global_path.display()));
                }
                if requested_preset.is_some() {
                    preset_confine_to_roots = saved_confine;
                    confine_to_roots |= saved_confine;
                    preset_settings = Some(pi_settings::WorkspaceSettingsOverlay::new(
                        global_path.clone(),
                        serde_json::Map::new(),
                    ));
                }
                diagnostics.push(ResourceDiagnostic::for_path(
                    DiagnosticKind::Warning,
                    global_path.clone(),
                    error.to_string(),
                ));
            }
        }
    }

    for additional in &config.additional_dirs {
        let expanded = expand_tilde_path(&additional.to_string_lossy());
        let resolved = if expanded.is_absolute() {
            expanded
        } else {
            config.cwd.join(expanded)
        };
        entries.push(WorkspaceRootEntry::from_path(resolved));
    }

    let spec = build_workspace_spec(&config.cwd, &entries).map_err(|error| error.to_string())?;
    Ok(ResolvedCodingWorkspace {
        spec,
        confine_to_roots,
        preset_confine_to_roots,
        preset_settings,
        active_workspace_name,
        active_workspace_description,
        workspace_instructions,
        workspaces_file,
        configured_workspaces,
        diagnostics,
    })
}

#[cfg(test)]
mod tests {
    use pi::StoredCredential;
    use pi_plugin_mcp_session::McpCredentialSnapshot;

    use super::*;
    use crate::modify_credentials;

    #[test]
    fn disk_credential_revisions_ignore_unrelated_names_and_distinguish_unreadable_stores() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("mcp.json"),
            serde_json::json!({
                "mcpServers":{"server":{"url":"https://example.invalid/mcp", "auth":{"provider":"watched"}}}
            })
            .to_string(),
        )
        .unwrap();
        let watch = pi_plugin_mcp::McpLibrary::new(directory.path(), None, false)
            .supervised_credential_watch()
            .unwrap();
        let repo = FileCredentialRepository::new(directory.path());
        let initial =
            McpCredentialSnapshot::capture(repo.clone(), watch.clone()).provider_revisions();
        modify_credentials(directory.path(), |credentials| {
            credentials.insert("unrelated".into(), StoredCredential::api_key("unrelated"));
        })
        .unwrap();
        assert_eq!(
            McpCredentialSnapshot::capture(repo.clone(), watch.clone()).provider_revisions(),
            initial
        );
        modify_credentials(directory.path(), |credentials| {
            credentials.insert("watched".into(), StoredCredential::api_key("watched-key"));
        })
        .unwrap();
        let signed_in =
            McpCredentialSnapshot::capture(repo.clone(), watch.clone()).provider_revisions();
        assert_ne!(signed_in, initial);
        std::fs::write(directory.path().join("auth.json"), "not JSON").unwrap();
        let unavailable =
            McpCredentialSnapshot::capture(repo.clone(), watch.clone()).provider_revisions();
        assert!(unavailable != initial && unavailable != signed_in);
        std::fs::write(directory.path().join("auth.json"), "{}").unwrap();
        assert_eq!(
            McpCredentialSnapshot::capture(repo, watch).provider_revisions(),
            initial
        );
        assert!(!directory.path().join("mcp-auth.json").exists());
    }

    #[test]
    fn workspaces_json_resolves_global_presets_and_ignores_project_pi_directory() {
        let root = tempfile::tempdir().unwrap();
        let root_canonical = std::fs::canonicalize(root.path()).unwrap();
        let agent_dir = root_canonical.join("agent");
        let service_dir = root_canonical.join("order-service");
        let proto_dir = root_canonical.join("shared-proto");
        let web_dir = root_canonical.join("order-web");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::create_dir_all(service_dir.join(".pi")).unwrap();
        std::fs::create_dir_all(&proto_dir).unwrap();
        std::fs::create_dir_all(&web_dir).unwrap();

        std::fs::write(
            agent_dir.join("workspaces.json"),
            serde_json::json!([
                {
                    "name": "order-fullstack",
                    "primaryRoot": service_dir,
                    "roots": [
                        { "name": "proto", "path": "../shared-proto" }
                    ],
                    "confineToRoots": false,
                    "default": true,
                    "description": "Order service + shared proto"
                }
            ])
            .to_string(),
        )
        .unwrap();

        // Any `<cwd>/.pi/workspace.json` file is ignored; workspace roots come solely from
        // `<agent_dir>/workspaces.json` and explicit CLI `--add-dir` paths.
        std::fs::write(
            service_dir.join(".pi/workspace.json"),
            r#"{"roots":["../order-web"],"confineToRoots":true}"#,
        )
        .unwrap();

        assert_eq!(
            resolve_workspace_preset_cwd(&agent_dir, "default").unwrap(),
            service_dir
        );

        let mut config = Config::new(service_dir.clone(), agent_dir);
        config.workspace_preset = Some("order-fullstack".into());
        config.additional_dirs = vec![web_dir.clone()];

        let resolved = load_coding_workspace(&config).unwrap();
        assert_eq!(resolved.spec.roots().len(), 3);
        assert_eq!(
            resolved.active_workspace_name.as_deref(),
            Some("order-fullstack")
        );
        assert_eq!(resolved.configured_workspaces.len(), 1);
        assert!(!resolved.confine_to_roots);
        assert!(
            resolved
                .spec
                .roots()
                .iter()
                .any(|entry| entry.path == web_dir)
        );
    }

    #[test]
    fn sync_agent_schemas_writes_linked_settings_and_workspace_schemas_idempotently() {
        let root = tempfile::tempdir().unwrap();
        let agent_dir = root.path().join("agent");
        let service_dir = root.path().join("service");
        std::fs::create_dir_all(&service_dir).unwrap();

        sync_agent_schemas(&agent_dir).unwrap();
        let schemas_dir = agent_dir.join(AGENT_SCHEMAS_DIR_NAME);
        let settings_schema_path = schemas_dir.join("settings.schema.json");
        let workspaces_schema_path = schemas_dir.join("workspaces.schema.json");
        assert!(settings_schema_path.is_file());
        assert!(workspaces_schema_path.is_file());
        assert!(!schemas_dir.join("workspace.schema.json").exists());

        let workspaces_schema: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&workspaces_schema_path).unwrap())
                .unwrap();
        assert_eq!(
            workspaces_schema["$defs"]["WorkspacePreset"]["properties"]["settings"]["$ref"],
            "./settings.schema.json"
        );

        // Idempotent repeat sync leaves identical contents.
        let before = std::fs::read_to_string(&settings_schema_path).unwrap();
        sync_agent_schemas(&agent_dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(&settings_schema_path).unwrap(),
            before
        );

        // Object-wrapped workspaces.json with $schema resolves presets and inline settings cleanly.
        let canonical_service = std::fs::canonicalize(&service_dir).unwrap();
        std::fs::write(
            agent_dir.join("workspaces.json"),
            serde_json::json!({
                "$schema": "./schemas/workspaces.schema.json",
                "workspaces": [
                    {
                        "name": "fast",
                        "primaryRoot": canonical_service,
                        "default": true,
                        "settings": {
                            "defaultModel": "claude-haiku-4-5"
                        }
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let (name, cwd) = resolve_workspace_preset(&agent_dir, "default").unwrap();
        assert_eq!(name, "fast");
        assert_eq!(cwd, canonical_service);
    }

    #[test]
    fn load_coding_workspace_propagates_descriptions_and_instructions_with_missing_file_warning() {
        let root = tempfile::tempdir().unwrap();
        let agent_dir = root.path().join("agent");
        let web_dir = root.path().join("ad_web");
        let idl_dir = root.path().join("oe_idl");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::create_dir_all(&web_dir).unwrap();
        std::fs::create_dir_all(&idl_dir).unwrap();

        let canonical_web = std::fs::canonicalize(&web_dir).unwrap();
        let canonical_idl = std::fs::canonicalize(&idl_dir).unwrap();

        std::fs::write(
            agent_dir.join("workspaces.json"),
            serde_json::json!([
                {
                    "name": "ad-stack",
                    "primaryRoot": canonical_web,
                    "description": "Ad web + IDL",
                    "instructions": "Always update IDL before backend.",
                    "instructionsFile": "missing-overview.md",
                    "roots": [
                        {
                            "name": "idl",
                            "path": canonical_idl,
                            "description": "Shared Thrift IDL"
                        }
                    ]
                }
            ])
            .to_string(),
        )
        .unwrap();

        let mut config = Config::new(canonical_web, agent_dir);
        config.workspace_preset = Some("ad-stack".into());
        let resolved = load_coding_workspace(&config).unwrap();

        assert_eq!(
            resolved.active_workspace_description.as_deref(),
            Some("Ad web + IDL")
        );
        assert_eq!(
            resolved
                .workspace_instructions
                .as_ref()
                .map(|file| file.content.as_str()),
            Some("Always update IDL before backend.")
        );
        let idl_root = resolved
            .spec
            .roots()
            .iter()
            .find(|entry| entry.name == "idl")
            .expect("idl root");
        assert_eq!(idl_root.description.as_deref(), Some("Shared Thrift IDL"));
        assert!(
            resolved
                .diagnostics
                .iter()
                .any(|diag| diag.message.contains("instructionsFile"))
        );

        let plugin = resolved.into_plugin();
        assert!(plugin.config().lazy_root_context_files);
    }
}
