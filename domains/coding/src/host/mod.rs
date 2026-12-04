//! Product host facade, configuration, settings adaptation, and project trust.

mod config;
mod features;
mod features_command;
mod pi;
pub(crate) mod settings;
pub(crate) mod trust;

pub(crate) use config::expand_tilde_path;
pub use config::{Config, default_agent_dir};
pub use features::Features;
pub(crate) use features_command::FeaturesPlugin;
pub use pi::{Pi, PiBuilder};
pub use trust::{
    ProjectTrustError, ProjectTrustEvaluation, ProjectTrustOption, ProjectTrustPromptRequest,
    ProjectTrustService,
};
