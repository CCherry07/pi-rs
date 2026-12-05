#![forbid(unsafe_code)]
#![warn(unreachable_pub)]

//! Coding product composition for the shared Pi runtime and session framework.

mod auth;
mod generation;
mod host;
pub mod plugins;
mod prompt;
mod raw_json;
mod session;
pub mod skills;

#[cfg(test)]
mod test_support;

pub use auth::{check_auth, modify_credentials, read_credentials, read_stored_credential};
pub use generation::ProductSessionFactory;
pub(crate) use host::expand_tilde_path;
pub use host::{
    Config, Features, Pi, PiBuilder, ProjectTrustError, ProjectTrustEvaluation, ProjectTrustOption,
    ProjectTrustPromptRequest, ProjectTrustService, ResolvedCodingWorkspace, default_agent_dir,
    load_coding_workspace, mcp_client_auth, resolve_workspace_preset_cwd,
};
pub use pi::provider::{StoredCredential, pkce_s256_challenge};
pub use pi::providers::catalog::{AuthCheckOptions, AuthCheckResult, AuthCheckStatus};
pub use pi_plugin_gateways::{gateway_definitions, kimi_oauth, meta_oauth, radius};
pub use pi_plugin_memory_hermes::curator;
pub use pi_plugin_workspace::WorkspacePlugin;
pub use session::{CodingCompactionPolicy, CodingShellExecutor};
