//! Generation-scoped MCP supervision and tool-selection availability preparation.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use pi_provider::CredentialRepository;
use pi_session::{
    GenerationFreshness, LiveRuntimeScopeId, RestoredSessionConfiguration, RestoredToolSelection,
    SessionError, SessionGenerationOverlay, ToolSelectionAvailability,
};

use super::{McpCredentialSnapshot, McpSessionCache, McpToolSelectionBinding};

pub struct ProgrammaticMcpInput<'a> {
    pub credentials: Arc<dyn CredentialRepository>,
    pub runtime_scope: LiveRuntimeScopeId,
    pub generation_overlay: &'a SessionGenerationOverlay,
    pub restored_configuration: Option<&'a RestoredSessionConfiguration>,
    pub servers: Vec<pi_plugin_mcp::McpExtensionServerDefinition>,
    pub client_auth: &'a pi_plugin_mcp::McpClientAuth,
    pub session_cache: &'a McpSessionCache,
}

pub struct PreparedMcpSessionGeneration {
    pub plugin: Option<Arc<dyn pi_plugin::Plugin>>,
    pub freshness: Option<Arc<dyn GenerationFreshness>>,
    pub tool_selection: BTreeMap<String, ToolSelectionAvailability>,
    pub selection_binding: McpToolSelectionBinding,
}

/// Computes `(preserved_selected_tools, historical_candidates)` permitted by the generation overlay.
pub fn filtered_restored_mcp_selection(
    restored_configuration: Option<&RestoredSessionConfiguration>,
    generation_overlay: &SessionGenerationOverlay,
) -> (Vec<String>, Vec<String>) {
    let selected = match restored_configuration.map(|state| &state.active_tools) {
        Some(RestoredToolSelection::Selected(names)) => names.clone(),
        _ => Vec::new(),
    };
    let candidates = restored_configuration
        .map(|state| state.historical_selected_tool_names.clone())
        .unwrap_or_default();
    let permitted = |names: Vec<String>| {
        names
            .into_iter()
            .filter(|name| generation_overlay.allows_tool(name))
            .collect()
    };
    (permitted(selected), permitted(candidates))
}

/// Prepares a purely programmatic MCP generation from caller-supplied server definitions,
/// performing no local `mcp.json` reads and registering no CLI `/mcp` commands.
pub async fn prepare_programmatic_mcp(
    input: ProgrammaticMcpInput<'_>,
) -> Result<PreparedMcpSessionGeneration, SessionError> {
    let selection_binding = McpToolSelectionBinding::default();
    if input.servers.is_empty() {
        return Ok(PreparedMcpSessionGeneration {
            plugin: None,
            freshness: None,
            tool_selection: BTreeMap::new(),
            selection_binding,
        });
    }
    let (selected, candidates) =
        filtered_restored_mcp_selection(input.restored_configuration, input.generation_overlay);
    let library = pi_plugin_mcp::McpLibrary::new(Path::new(""), None, false)
        .with_tool_search_registration(false)
        .with_command_values(false)
        .with_configured_servers(false)
        .with_management_registration(false)
        .with_client_auth(input.client_auth.clone())
        .with_preserved_tool_selection(selected)
        .with_tool_selection_candidates(candidates)
        .with_tool_selection_reader(selection_binding.reader())
        .with_extension_servers(input.servers)
        .map_err(SessionError::Runtime)?;

    supervise_mcp_library(
        library,
        input.credentials,
        input.runtime_scope,
        selection_binding,
        input.session_cache,
    )
    .await
}

/// Attaches generation-scoped supervision, credential baseline tracking, and tool-selection
/// availability projection onto an already-configured [`pi_plugin_mcp::McpLibrary`].
pub async fn supervise_mcp_library(
    library: pi_plugin_mcp::McpLibrary,
    credentials: Arc<dyn CredentialRepository>,
    runtime_scope: LiveRuntimeScopeId,
    selection_binding: McpToolSelectionBinding,
    session_cache: &McpSessionCache,
) -> Result<PreparedMcpSessionGeneration, SessionError> {
    let snapshot = McpCredentialSnapshot::capture(
        credentials,
        library
            .supervised_credential_watch()
            .map_err(SessionError::Runtime)?,
    );
    let prepared = library
        .prepare_supervised_generation(
            session_cache.owner(runtime_scope),
            snapshot.provider_revisions(),
        )
        .await
        .map_err(SessionError::Runtime)?;

    let mut tool_selection: BTreeMap<_, _> = prepared
        .temporarily_unavailable_tools
        .into_iter()
        .map(|name| (name, ToolSelectionAvailability::TemporarilyUnavailable))
        .collect();
    tool_selection.extend(
        prepared
            .unresolved_tool_selection
            .into_iter()
            .map(|name| (name, ToolSelectionAvailability::UnresolvedUntilInventory)),
    );
    let readiness = prepared.readiness_watch.ok_or_else(|| {
        SessionError::Runtime("MCP preparation omitted its readiness owner".into())
    })?;
    session_cache.stage(runtime_scope, readiness.downgrade());
    let freshness = snapshot.with_readiness(readiness);

    Ok(PreparedMcpSessionGeneration {
        plugin: Some(prepared.plugin),
        freshness: Some(freshness),
        tool_selection,
        selection_binding,
    })
}
