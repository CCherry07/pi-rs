//! Command-line argument schema, runtime configuration bootstrap, and project-trust resolution.

mod args;
mod bootstrap;
mod trust;

pub(crate) use args::{
    AuthCommand, Cli, CliCommand, DaemonCommand, DaemonWorktreeCommand, OutputMode, PluginCommand,
    PluginPublishCommand, split_extension_flags,
};
pub(crate) use bootstrap::{
    AppConfig, ensure_javascript_host_available, javascript_host_required, prepare_session_launch,
    resolve_app_config,
};
pub(crate) use trust::{
    evaluate_noninteractive_project_trust, resolve_project_trust,
    resolve_project_trust_with_js_host,
};
