#![forbid(unsafe_code)]
#![warn(unreachable_pub)]

//! Coding product composition for the shared Pi runtime and session framework.

mod auth;
mod generation;
mod host;
mod mcp;
pub mod plugins;
mod prompt;
mod providers;
mod raw_json;
mod session;
pub mod skills;

#[cfg(test)]
mod test_support;

pub use auth::{
    AuthCheckOptions, AuthCheckResult, AuthCheckStatus, StoredCredential, check_auth,
    modify_credentials, pkce_s256_challenge, read_credentials, read_stored_credential,
};
pub use generation::ProductSessionFactory;
pub(crate) use host::expand_tilde_path;
pub use host::{
    Config, Features, Pi, PiBuilder, ProjectTrustError, ProjectTrustEvaluation, ProjectTrustOption,
    ProjectTrustPromptRequest, ProjectTrustService, default_agent_dir,
};
pub use mcp::mcp_client_auth;
pub use pi_plugin_gateways::{gateway_definitions, kimi_oauth, meta_oauth, radius};
pub use pi_plugin_memory_hermes::curator;
pub use pi_sdk::projects;
pub use session::{CodingCompactionPolicy, CodingShellExecutor};
