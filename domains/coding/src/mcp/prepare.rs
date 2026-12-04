//! Generation-scoped MCP supervision and tool-selection availability preparation.

use std::collections::BTreeMap;
use std::sync::Arc;

use pi_session::{
    GenerationFreshness, LiveRuntimeScopeId, RestoredSessionConfiguration, RestoredToolSelection,
    SessionError, SessionGenerationOverlay, ToolSelectionAvailability,
};

use crate::Config;

use super::{McpCredentialSnapshot, McpSessionCache, McpToolSelectionBinding};

pub(crate) struct McpPreparationInput<'a> {
    pub config: &'a Config,
    pub project_trusted: bool,
    pub has_js_host: bool,
    pub runtime_scope: LiveRuntimeScopeId,
    pub generation_overlay: &'a SessionGenerationOverlay,
    pub restored_configuration: Option<&'a RestoredSessionConfiguration>,
    pub extension_servers: Vec<pi_plugin_mcp::McpExtensionServerDefinition>,
    pub client_auth: &'a pi_plugin_mcp::McpClientAuth,
    pub oauth_host: Option<&'a Arc<dyn pi_plugin_mcp::McpOAuthHost>>,
    pub session_cache: &'a McpSessionCache,
}

pub(crate) struct PreparedMcpGeneration {
    pub plugin: Option<Arc<dyn pi_plugin::Plugin>>,
    pub freshness: Option<Arc<dyn GenerationFreshness>>,
    pub tool_selection: BTreeMap<String, ToolSelectionAvailability>,
    pub selection_binding: McpToolSelectionBinding,
}

pub(crate) async fn prepare_generation_mcp(
    input: McpPreparationInput<'_>,
) -> Result<PreparedMcpGeneration, SessionError> {
    let selection_binding = McpToolSelectionBinding::default();
    let register_mcp_management =
        input.config.load_mcp_config || !input.extension_servers.is_empty();

    // A JavaScript host keeps an empty lifecycle-only MCP candidate so removing the last
    // extension registration retires its previous connection on generation activation.
    if !input.config.load_mcp_config && !input.has_js_host {
        return Ok(PreparedMcpGeneration {
            plugin: None,
            freshness: None,
            tool_selection: BTreeMap::new(),
            selection_binding,
        });
    }

    let selected = match input
        .restored_configuration
        .map(|state| &state.active_tools)
    {
        Some(RestoredToolSelection::Selected(names)) => names.clone(),
        _ => Vec::new(),
    };
    let candidates = input
        .restored_configuration
        .map(|state| state.historical_selected_tool_names.clone())
        .unwrap_or_default();
    let permitted = |names: Vec<String>| {
        names
            .into_iter()
            .filter(|name| input.generation_overlay.allows_tool(name))
            .collect()
    };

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
    .with_preserved_tool_selection(permitted(selected))
    .with_tool_selection_candidates(permitted(candidates))
    .with_tool_selection_reader(selection_binding.reader())
    .with_extension_servers(input.extension_servers)
    .map_err(SessionError::Runtime)?;

    if let Some(host) = input.oauth_host {
        library = library.with_oauth_host(host.clone());
    }

    let credentials = McpCredentialSnapshot::capture(
        &input.config.agent_dir,
        library
            .supervised_credential_watch()
            .map_err(SessionError::Runtime)?,
    );
    let prepared = library
        .prepare_supervised_generation(
            input.session_cache.owner(input.runtime_scope),
            credentials.provider_revisions(),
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
    input
        .session_cache
        .stage(input.runtime_scope, readiness.downgrade());
    let freshness = credentials.with_readiness(readiness);

    Ok(PreparedMcpGeneration {
        plugin: Some(prepared.plugin),
        freshness: Some(freshness),
        tool_selection,
        selection_binding,
    })
}
