//! Unified [`CodingContextExt`] trait for reading workspace & host facts from [`Environment`].

use std::path::PathBuf;

use pi_core::Environment;

use crate::{
    AGENT_DIR_ENV_KEY, CodingHostContext, PROJECT_TRUSTED_ENV_KEY, WORKSPACE_METADATA_KEY,
    WorkspaceSnapshot, decode_workspace_metadata_raw,
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("coding workspace is not attached to the active environment")]
pub struct MissingWorkspaceError;

/// Unified Coding environment accessor implemented for [`Environment`] and (with
/// the `plugin` feature) all `pi-plugin` execution/preparation contexts.
///
/// Lookups use the zero-cost in-process typed extension fast path and fall back
/// transparently to JSON metadata across `cdylib` boundaries.
pub trait CodingContextExt {
    fn coding_env(&self) -> &Environment;

    fn workspace(&self) -> Option<WorkspaceSnapshot> {
        let env = self.coding_env();
        if let Some(snapshot) = env.get::<WorkspaceSnapshot>() {
            return Some(snapshot.clone());
        }
        let raw = env.metadata_raw(WORKSPACE_METADATA_KEY)?;
        decode_workspace_metadata_raw(raw, None)
            .ok()
            .map(|spec| spec.snapshot())
    }

    fn cwd(&self) -> Option<PathBuf> {
        self.workspace().map(|ws| ws.cwd().to_path_buf())
    }

    fn require_workspace(&self) -> Result<WorkspaceSnapshot, MissingWorkspaceError> {
        self.workspace().ok_or(MissingWorkspaceError)
    }

    fn require_cwd(&self) -> Result<PathBuf, MissingWorkspaceError> {
        self.cwd().ok_or(MissingWorkspaceError)
    }

    fn agent_dir(&self) -> Option<PathBuf> {
        let env = self.coding_env();
        if let Some(host) = env.get::<CodingHostContext>() {
            return Some(host.agent_dir.clone());
        }
        env.metadata::<PathBuf>(AGENT_DIR_ENV_KEY).ok().flatten()
    }

    fn project_trusted(&self) -> bool {
        let env = self.coding_env();
        if let Some(host) = env.get::<CodingHostContext>() {
            return host.project_trusted;
        }
        env.metadata::<bool>(PROJECT_TRUSTED_ENV_KEY)
            .ok()
            .flatten()
            .unwrap_or(false)
    }
}

impl CodingContextExt for Environment {
    fn coding_env(&self) -> &Environment {
        self
    }
}

#[cfg(feature = "plugin")]
mod plugin_support {
    use std::path::PathBuf;

    use pi_core::{AbortSignal, Environment};
    use pi_plugin::{
        AgentPluginContext, CommandContext, CommandSessionContext, InputContext,
        PluginContextHandle, PrepareContext, ProviderCallContext, ProviderPluginContext,
        SessionContext, SessionPluginContext, ToolContext,
    };

    use crate::{
        CodingContextExt, CodingHostContext, WorkspaceSnapshot, WorkspaceSpec, coding_environment,
        workspace_environment,
    };

    macro_rules! impl_coding_context {
        ($($ty:ty),* $(,)?) => {
            $(
                impl CodingContextExt for $ty {
                    fn coding_env(&self) -> &Environment {
                        self.env()
                    }
                }
            )*
        };
    }

    impl_coding_context!(
        PrepareContext,
        ToolContext,
        CommandContext,
        AgentPluginContext,
        InputContext,
        SessionPluginContext,
        ProviderPluginContext,
        ProviderCallContext,
        PluginContextHandle,
        SessionContext,
        CommandSessionContext,
    );

    /// Constructs a standalone [`ToolContext`] bound to a single-root Coding workspace.
    pub fn standalone_tool_context(
        cwd: impl Into<PathBuf>,
        abort_signal: AbortSignal,
    ) -> ToolContext {
        ToolContext::standalone(abort_signal)
            .with_env(workspace_environment(WorkspaceSpec::from_cwd(cwd)))
    }

    /// Constructs a standalone [`ToolContext`] bound to an explicit [`WorkspaceSnapshot`].
    pub fn standalone_tool_context_in(
        workspace: impl Into<WorkspaceSnapshot>,
        abort_signal: AbortSignal,
    ) -> ToolContext {
        ToolContext::standalone(abort_signal).with_env(workspace_environment(workspace))
    }

    /// Constructs a standalone [`CommandContext`] bound to a single-root Coding workspace.
    pub fn standalone_command_context(
        cwd: impl Into<PathBuf>,
        abort_signal: AbortSignal,
    ) -> CommandContext {
        CommandContext::standalone(abort_signal)
            .with_env(workspace_environment(WorkspaceSpec::from_cwd(cwd)))
    }

    /// Constructs a Coding [`PrepareContext`] with workspace, `agent_dir`, and `project_trusted`.
    pub fn coding_prepare_context(
        workspace: impl Into<WorkspaceSnapshot>,
        agent_dir: impl Into<PathBuf>,
        project_trusted: bool,
    ) -> PrepareContext {
        PrepareContext::new(coding_environment(
            workspace,
            Some(CodingHostContext::new(agent_dir, project_trusted)),
        ))
    }
}

#[cfg(feature = "plugin")]
pub use plugin_support::{
    coding_prepare_context, standalone_command_context, standalone_tool_context,
    standalone_tool_context_in,
};
