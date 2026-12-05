//! Coding's imperative disk shell: loads `models.json`, `models-store.json`, `~/.codex`,
//! `auth.json`, `workspace.json`, and `.pi/mcp.json` from disk and feeds pure values/traits
//! into the SDK.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pi::provider::process_env_lookup;
use pi::providers::catalog::{BuiltinProviderSet, ProviderCatalogConfig};
use pi::runtime::{DiagnosticKind, ResourceDiagnostic};
use pi::session::{
    LiveRuntimeScopeId, RestoredSessionConfiguration, SessionError, SessionGenerationOverlay,
};
use pi_plugin_mcp::{McpClientAuth, McpOAuthCredentialStore};
use pi_plugin_mcp_session::{
    McpSessionCache, McpToolSelectionBinding, PreparedMcpSessionGeneration, build_mcp_client_auth,
    filtered_restored_mcp_selection, supervise_mcp_library,
};
use pi_plugin_openai::CodexCredentials;
use pi_plugin_workspace::{
    GlobalWorkspaceDocument, ProjectWorkspaceDocument, WorkspaceConfig, WorkspacePlugin,
    WorkspaceRootEntry, build_workspace_spec,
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

    catalog.with_radius_cached_models(load_radius_models_cache(&config.agent_dir))
}

/// Persists any live-refreshed Radius catalogs back into `<agent_dir>/models-store.json`.
pub(crate) fn persist_refreshed_catalog_caches(agent_dir: &Path, builtins: &BuiltinProviderSet) {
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

fn load_radius_models_cache(agent_dir: &Path) -> BTreeMap<String, Vec<pi_core::ModelSpec>> {
    let mut cached = BTreeMap::new();
    for id in configured_radius_gateways_on_disk(agent_dir).into_keys() {
        if let Some(models) =
            pi_plugin_gateways::radius::read_models_store_chat_models(agent_dir, &id)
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
    let register_mcp_management =
        input.config.load_mcp_config || !input.extension_servers.is_empty();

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

    let mut library = pi_plugin_mcp::McpLibrary::new(
        &input.config.agent_dir,
        Some(&input.config.cwd),
        input.project_trusted,
    )
    .with_tool_search_registration(false)
    .with_command_values(true)
    .with_configured_servers(input.config.load_mcp_config)
    .with_management_registration(register_mcp_management)
    .with_client_auth(input.client_auth.clone())
    .with_preserved_tool_selection(selected)
    .with_tool_selection_candidates(candidates)
    .with_tool_selection_reader(selection_binding.reader())
    .with_extension_servers(input.extension_servers)
    .map_err(SessionError::Runtime)?;

    if let Some(host) = input.oauth_host {
        library = library.with_oauth_host(host.clone());
    }

    supervise_mcp_library(
        library,
        FileCredentialRepository::new(&input.config.agent_dir),
        input.runtime_scope,
        selection_binding,
        input.session_cache,
    )
    .await
}

/// Resolves the canonical primary `cwd` of a named preset in `<agent_dir>/workspace.json`.
pub fn resolve_workspace_preset_cwd(
    agent_dir: &Path,
    preset_name: &str,
) -> Result<PathBuf, String> {
    let path = agent_dir.join("workspace.json");
    let raw = std::fs::read_to_string(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!(
                "workspace preset '{preset_name}' requested, but {} does not exist",
                path.display()
            )
        } else {
            format!("failed to read {}: {error}", path.display())
        }
    })?;
    let document = GlobalWorkspaceDocument::parse_json(&raw)
        .map_err(|error| format!("{} ({error})", path.display()))?;
    let effective_name = if preset_name == "default" && !document.workspaces.contains_key("default")
    {
        document
            .default_workspace
            .as_deref()
            .ok_or_else(|| format!("{} has no defaultWorkspace configured", path.display()))?
    } else {
        preset_name
    };
    let preset = document
        .preset(effective_name)
        .map_err(|error| format!("{} ({error})", path.display()))?;
    let expanded = expand_tilde_path(&preset.cwd.to_string_lossy());
    let resolved = if expanded.is_absolute() {
        expanded
    } else {
        agent_dir.join(expanded)
    };
    std::fs::canonicalize(&resolved).map_err(|error| {
        format!(
            "cannot access workspace preset '{effective_name}' cwd {}: {error}",
            resolved.display()
        )
    })
}

#[derive(Debug, Clone)]
pub struct ResolvedCodingWorkspace {
    pub spec: pi_core::WorkspaceSpec,
    pub confine_to_roots: bool,
    pub diagnostics: Vec<ResourceDiagnostic>,
}

impl ResolvedCodingWorkspace {
    pub fn into_plugin(self) -> WorkspacePlugin {
        WorkspacePlugin::from_config(WorkspaceConfig {
            workspace: Some(self.spec),
            confine_to_roots: self.confine_to_roots,
            register_command: true,
            ..WorkspaceConfig::default()
        })
    }
}

/// Loads `<agent_dir>/workspace.json`, trusted `<cwd>/.pi/workspace.json`, saved session roots,
/// and CLI `--add-dir` paths into a pure [`ResolvedCodingWorkspace`].
pub fn load_coding_workspace(
    config: &Config,
    project_trusted: bool,
) -> Result<ResolvedCodingWorkspace, String> {
    let mut diagnostics = Vec::new();
    let mut entries = Vec::new();
    let mut confine_to_roots = false;

    if let Some(saved) = &config.workspace {
        for root in saved.roots() {
            if root.id != *saved.spec().primary_root_id() {
                entries.push(WorkspaceRootEntry::new(
                    root.name.clone(),
                    root.path.clone(),
                ));
            }
        }
    }

    if config.load_workspace_config {
        if let Some(preset_name) = config
            .workspace_preset
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            let global_path = config.agent_dir.join("workspace.json");
            let raw = std::fs::read_to_string(&global_path).map_err(|error| {
                format!(
                    "failed to read {} for workspace '{preset_name}': {error}",
                    global_path.display()
                )
            })?;
            let doc = GlobalWorkspaceDocument::parse_json(&raw)
                .map_err(|error| format!("{} ({error})", global_path.display()))?;
            let effective_name =
                if preset_name == "default" && !doc.workspaces.contains_key("default") {
                    doc.default_workspace.as_deref().ok_or_else(|| {
                        format!(
                            "{} has no defaultWorkspace configured",
                            global_path.display()
                        )
                    })?
                } else {
                    preset_name
                };
            let preset = doc
                .preset(effective_name)
                .map_err(|error| format!("{} ({error})", global_path.display()))?;
            let preset_base = {
                let expanded = expand_tilde_path(&preset.cwd.to_string_lossy());
                if expanded.is_absolute() {
                    expanded
                } else {
                    config.agent_dir.join(expanded)
                }
            };
            confine_to_roots |= preset.confine_to_roots;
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
                });
            }
        }

        if project_trusted {
            let project_path = config.cwd.join(".pi").join("workspace.json");
            match std::fs::read_to_string(&project_path) {
                Ok(raw) => match ProjectWorkspaceDocument::parse_json(&raw) {
                    Ok(doc) => {
                        if let Some(confine) = doc.confine_to_roots {
                            confine_to_roots |= confine;
                        }
                        for root in doc.roots {
                            let expanded = expand_tilde_path(&root.path.to_string_lossy());
                            let resolved = if expanded.is_absolute() {
                                expanded
                            } else {
                                config.cwd.join(expanded)
                            };
                            entries.push(WorkspaceRootEntry {
                                name: root.name,
                                path: resolved,
                            });
                        }
                    }
                    Err(error) => {
                        diagnostics.push(ResourceDiagnostic {
                            kind: DiagnosticKind::Warning,
                            message: error.to_string(),
                            path: project_path,
                        });
                    }
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    diagnostics.push(ResourceDiagnostic {
                        kind: DiagnosticKind::Warning,
                        message: format!("failed to read workspace.json: {error}"),
                        path: project_path,
                    });
                }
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
    fn workspace_json_resolves_global_presets_and_gates_project_workspace_on_trust() {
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
            agent_dir.join("workspace.json"),
            serde_json::json!({
                "defaultWorkspace": "order-fullstack",
                "workspaces": {
                    "order-fullstack": {
                        "cwd": service_dir,
                        "roots": [
                            { "name": "proto", "path": "../shared-proto" }
                        ],
                        "confineToRoots": false
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        std::fs::write(
            service_dir.join(".pi/workspace.json"),
            serde_json::json!({
                "roots": [
                    { "name": "web", "path": "../order-web" }
                ],
                "confineToRoots": true
            })
            .to_string(),
        )
        .unwrap();

        assert_eq!(
            resolve_workspace_preset_cwd(&agent_dir, "default").unwrap(),
            service_dir
        );

        let mut config = Config::new(service_dir.clone(), agent_dir);
        config.workspace_preset = Some("order-fullstack".into());

        // Untrusted project: global preset applies, but .pi/workspace.json is ignored.
        let untrusted = load_coding_workspace(&config, false).unwrap();
        assert_eq!(untrusted.spec.roots().len(), 2);
        assert!(!untrusted.confine_to_roots);

        // Trusted project: .pi/workspace.json roots and confineToRoots merge in.
        let trusted = load_coding_workspace(&config, true).unwrap();
        assert_eq!(trusted.spec.roots().len(), 3);
        assert!(trusted.confine_to_roots);
        assert!(
            trusted
                .spec
                .roots()
                .iter()
                .any(|entry| entry.name == "web" && entry.path == web_dir)
        );
    }
}
