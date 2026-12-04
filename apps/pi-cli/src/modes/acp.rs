use std::path::Path;

use pi_coding::ProjectTrustPromptRequest;
use pi_session::{MultiSessionManager, PluginContextBinding};
use tokio::sync::mpsc;

use super::finish_run;
use crate::cli::Cli;

pub(crate) async fn run_acp_stdio(
    cli: &Cli,
    sessions: MultiSessionManager,
    session_path: &Path,
    agent_dir: &Path,
    trust_requests: mpsc::UnboundedReceiver<ProjectTrustPromptRequest>,
    plugin_context_binding: PluginContextBinding,
) -> Result<(), String> {
    let sessions_dir = session_path
        .parent()
        .map_or_else(|| agent_dir.join("sessions"), Path::to_path_buf);
    // Keep the receiver alive so per-session trust resolution retains its
    // normal non-interactive request channel semantics.
    let _trust_requests = trust_requests;
    let result = tokio::select! {
        result = pi_acp::serve_stdio(
            sessions.clone(),
            cli.acp_options(sessions_dir).mcp_oauth_store(
                pi_plugin_mcp::McpOAuthCredentialStore::new(agent_dir.join("mcp-auth.json"))
            ),
        ) => result.map_err(|error| error.to_string()),
        () = plugin_context_binding.wait_for_shutdown() => Ok(()),
    };
    let shutdown = sessions.shutdown().await.map_err(|error| error.to_string());
    finish_run(result, shutdown)
}
