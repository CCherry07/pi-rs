#![forbid(unsafe_code)]
#![warn(unreachable_pub)]

//! Coding product composition for the shared Pi runtime and session framework.

mod auth;
mod daemon_host;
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
pub use daemon_host::{
    ActiveDaemonSessionInfo, CodingDaemonSessionRunner, CodingTimerSource,
    DEFAULT_DAEMON_SESSION_IDLE_TTL, DaemonClaimOutcome, ManagedWorktree, ManagedWorktreeService,
    WORKSPACE_ENTER_TOOL_NAME, WorkspaceEnterMode, WorkspaceEnterTool,
};
pub use generation::ProductSessionFactory;
pub(crate) use host::expand_tilde_path;
pub use host::{
    AGENT_SCHEMAS_DIR_NAME, Config, Features, Pi, PiBuilder, ProjectTrustError,
    ProjectTrustEvaluation, ProjectTrustOption, ProjectTrustPromptRequest, ProjectTrustService,
    ResolvedCodingWorkspace, default_agent_dir, load_coding_workspace, mcp_client_auth,
    resolve_configured_session_dir, resolve_workspace_preset, resolve_workspace_preset_cwd,
    resolve_workspace_preset_name, sync_agent_schemas, workspace_settings_context,
};
pub use pi::provider::{StoredCredential, pkce_s256_challenge};
pub use pi::providers::catalog::{AuthCheckOptions, AuthCheckResult, AuthCheckStatus};
pub use pi_plugin_gateways::{gateway_definitions, kimi_oauth, meta_oauth, radius};
pub use pi_plugin_memory_hermes::curator;
pub use pi_plugin_workspace::{
    WorkspacePlugin, parse_workspace_preset_metadata, workspace_session_directory_name,
};
pub use pi_session_jsonl as session_jsonl;
pub use pi_session_jsonl::{
    ExactSessionIdResolution, JsonlJournalBackend, JsonlSessionMetadata, JsonlSessionRepo,
    NewSessionTarget, StagedSessionImport, stage_session_import,
};
pub use pi_workspace::{
    AGENT_DIR_ENV_KEY, CodingContextExt, CodingHostContext, CreateSessionOptionsWorkspaceExt,
    MissingWorkspaceError, PROJECT_TRUSTED_ENV_KEY, SessionHeaderWorkspaceExt,
    WORKSPACE_METADATA_KEY, WORKSPACE_WIRE_CWD_KEY, WorkspaceError, WorkspaceRoot, WorkspaceRootId,
    WorkspaceRootOwnership, WorkspaceSnapshot, WorkspaceSpec, attach_coding_environment,
    coding_environment, coding_prepare_context, workspace_environment,
};
pub use session::{CodingCompactionPolicy, CodingShellExecutor};

/// Returns [`pi::CreateSessionOptions`] configured for deferred local JSONL persistence at `path`.
pub fn jsonl_session_options(path: impl Into<std::path::PathBuf>) -> pi::CreateSessionOptions {
    pi::CreateSessionOptions::backend_spec(pi_session_jsonl::JsonlJournalBackend::deferred_spec(
        path,
    ))
}

/// Returns an immutable [`pi::plugin::PresentationRegistry`] populated with all first-party
/// built-in coding and feature tool presenters (`read`, `write`, `edit`, `hashline_edit`, `bash`,
/// `powershell`, `grep`, `find`, `ls`, `codemode`, `schedule`, `tool_search`, and Hermes
/// memory/skill tools).
///
/// Live runtime generations register these automatically via each tool plugin; this helper
/// lets standalone frontends, history viewers, benchmarks, and tests render coding tool cards
/// through the exact same plugin presenters without booting a full generation.
pub fn builtin_tool_presenters() -> pi::plugin::PresentationRegistry {
    use std::sync::Arc;

    use pi::plugin::{PluginId, PresentationRegistry, ToolPresenter};

    let presenters: Vec<(PluginId, Arc<dyn ToolPresenter>)> = vec![
        (
            PluginId::new("read"),
            Arc::new(pi_plugin_read::ReadPresenter),
        ),
        (
            PluginId::new("write-tool"),
            Arc::new(pi_plugin_write::WritePresenter),
        ),
        (
            PluginId::new("edit-tool"),
            Arc::new(pi_plugin_edit::EditPresenter),
        ),
        (
            PluginId::new("hashline-edit-tool"),
            Arc::new(pi_plugin_hashline_edit::HashlineEditPresenter),
        ),
        (
            PluginId::new("bash-tool"),
            Arc::new(pi_plugin_bash::BashPresenter),
        ),
        (
            PluginId::new("powershell-tool"),
            Arc::new(pi_plugin_powershell::PowerShellPresenter),
        ),
        (
            PluginId::new("grep-tool"),
            Arc::new(pi_plugin_grep::GrepPresenter),
        ),
        (
            PluginId::new("find-tool"),
            Arc::new(pi_plugin_find::FindPresenter),
        ),
        (
            PluginId::new("ls-tool"),
            Arc::new(pi_plugin_ls::LsPresenter),
        ),
        (
            PluginId::new("codemode"),
            Arc::new(pi_plugin_codemode::CodemodePresenter),
        ),
        (
            PluginId::new("schedule"),
            Arc::new(pi_plugin_schedule::SchedulePresenter),
        ),
        (
            PluginId::new("memory-hermes"),
            Arc::new(pi_plugin_memory_hermes::HermesMemoryPresenter),
        ),
        (
            PluginId::new("tool-search"),
            Arc::new(pi_plugin_tool_search::ToolSearchPresenter),
        ),
    ];
    PresentationRegistry::from_registered(presenters, Vec::new())
}
