//! Product host facade, configuration, disk-to-SDK adapters, settings adaptation, and project trust.

mod config;
pub(crate) mod disk_bridge;
mod features;
mod features_command;
mod pi;
pub(crate) mod settings;
pub(crate) mod trust;

pub(crate) use config::expand_tilde_path;
pub use config::{Config, default_agent_dir};
pub use disk_bridge::{
    ResolvedCodingWorkspace, load_coding_workspace, mcp_client_auth, resolve_workspace_preset_cwd,
};
pub use features::Features;
pub(crate) use features_command::FeaturesPlugin;
pub use pi::{Pi, PiBuilder};
pub use trust::{
    ProjectTrustError, ProjectTrustEvaluation, ProjectTrustOption, ProjectTrustPromptRequest,
    ProjectTrustService,
};
