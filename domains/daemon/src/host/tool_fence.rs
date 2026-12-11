use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{ToolCallId, ToolResult, ToolSpec};
use pi_daemon_kernel::{DaemonHomeMemory, DaemonHomePathKind, apply_chain_depth_to_environment};
use pi_plugin::{
    CoreError, RegistriesBuilder, Tool, ToolContext, ToolError, ToolLoadout, ToolLoadoutChanges,
    ToolUpdateSink,
};
use pi_plugin_schedule::{ScheduleOptions, SchedulePlugin};
use pi_plugin_workspace::WorkspacePathGuard;
use pi_workspace::{WorkspaceSpec, attach_coding_environment};
use serde_json::{Value, value::RawValue};

use super::workspace_tool::{DaemonSessionState, DaemonWorkspaceState, WorkspaceEnterMode};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PathArgMode {
    None,
    OptionalDefaultCwd,
    ReadRequired,
    MutatingRequired,
}

fn extract_requested_path(parsed: &Value) -> Option<&str> {
    parsed
        .get("path")
        .or_else(|| parsed.get("file_path"))
        .and_then(Value::as_str)
}

pub(super) fn is_personal_notes_args(
    home_memory: &DaemonHomeMemory,
    cwd: &Path,
    raw_args: &str,
) -> bool {
    let Ok(parsed) = serde_json::from_str::<Value>(raw_args) else {
        return false;
    };
    let Some(requested) = extract_requested_path(&parsed) else {
        return false;
    };
    home_memory.classify_tool_path(cwd, requested) == DaemonHomePathKind::PersonalNotes
}

pub(super) fn check_daemon_tool_confinement(
    ws_state: &DaemonWorkspaceState,
    home_memory: &DaemonHomeMemory,
    is_background_wake: bool,
    tool_name: &str,
    path_mode: PathArgMode,
    raw_args: &str,
) -> Result<(), ToolError> {
    if path_mode == PathArgMode::None && !ws_state.confine_to_roots {
        return Ok(());
    }
    let parsed: Value = serde_json::from_str(raw_args)
        .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;

    let requested_for_home = match path_mode {
        PathArgMode::None => None,
        PathArgMode::OptionalDefaultCwd => Some(extract_requested_path(&parsed).unwrap_or(".")),
        PathArgMode::ReadRequired | PathArgMode::MutatingRequired => {
            extract_requested_path(&parsed)
        }
    };
    if let Some(requested) = requested_for_home {
        let kind = home_memory.classify_tool_path(ws_state.snapshot.cwd(), requested);
        if kind == DaemonHomePathKind::Instructions
            && path_mode == PathArgMode::MutatingRequired
            && is_background_wake
        {
            return Err(ToolError::Execution(format!(
                "Tool `{tool_name}` cannot modify protected daemon instructions `{}` during a background wake.",
                home_memory.instructions_path().display()
            )));
        }
        if kind == DaemonHomePathKind::PersonalNotes {
            return Ok(());
        }
    }

    if path_mode == PathArgMode::MutatingRequired {
        match ws_state.mode {
            Some(WorkspaceEnterMode::ReadOnly) => {
                let ws_label = ws_state.workspace_name.as_deref().unwrap_or("current");
                return Err(ToolError::Execution(format!(
                    "Tool `{tool_name}` is blocked because workspace `{ws_label}` was entered in `read_only` mode; call `workspace_enter` with `mode: \"isolated_worktree\"` before modifying files."
                )));
            }
            Some(WorkspaceEnterMode::IsolatedWorktree) => {
                let worktree_root = ws_state
                    .worktree
                    .as_ref()
                    .map(|wt| wt.worktree_path.as_path())
                    .unwrap_or_else(|| ws_state.snapshot.cwd());
                let wt_guard = WorkspacePathGuard::new(
                    WorkspaceSpec::from_cwd(worktree_root).snapshot(),
                    true,
                );
                if let Some(requested) = extract_requested_path(&parsed)
                    && wt_guard.check_path(requested).is_err()
                {
                    return Err(ToolError::InvalidArguments(format!(
                        "Tool `{tool_name}` path '{requested}' resolves outside the isolated Git worktree ({}); secondary workspace roots are read-only in `isolated_worktree` mode.",
                        worktree_root.display()
                    )));
                }
                return Ok(());
            }
            None => {}
        }
    }

    if !ws_state.confine_to_roots {
        return Ok(());
    }
    let guard = WorkspacePathGuard::new(ws_state.snapshot.clone(), true);
    match path_mode {
        PathArgMode::None => Ok(()),
        PathArgMode::OptionalDefaultCwd => {
            let requested = extract_requested_path(&parsed).unwrap_or(".");
            guard.check_path(requested).map(|_| ())
        }
        PathArgMode::ReadRequired | PathArgMode::MutatingRequired => {
            if let Some(requested) = extract_requested_path(&parsed) {
                guard.check_path(requested)?;
            }
            Ok(())
        }
    }
}

/// Wraps a [`Tool`] so every invocation dynamically rebinds `ToolContext` to the live
/// [`DaemonSessionState`] (`WorkspaceSnapshot`, `CodingHostContext`, `RunOutboxContext`,
/// and `FOLLOW_UP_DEPTH_METADATA_KEY`) and enforces symlink-safe [`WorkspacePathGuard`] confinement.
pub(super) struct DaemonBoundTool {
    inner: Arc<dyn Tool>,
    tool_name: String,
    state: Arc<DaemonSessionState>,
    path_mode: PathArgMode,
}

impl DaemonBoundTool {
    pub(super) fn new(
        inner: Arc<dyn Tool>,
        state: Arc<DaemonSessionState>,
        path_mode: PathArgMode,
    ) -> Self {
        let tool_name = inner.spec().name;
        Self {
            inner,
            tool_name,
            state,
            path_mode,
        }
    }

    fn rebind_context(
        &self,
        context: ToolContext,
    ) -> Result<(ToolContext, DaemonWorkspaceState), ToolError> {
        let ws_state = self
            .state
            .workspace
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut env = attach_coding_environment(
            context.env().to_builder(),
            ws_state.snapshot.clone(),
            Some(self.state.host_context()),
        )
        .build();
        if let Some(run_ctx) = self.state.effective_run_context() {
            env = env.with_extension(run_ctx);
        }
        let depth = self.state.current_chain_depth();
        env = apply_chain_depth_to_environment(&env, depth).map_err(|err| {
            ToolError::Execution(format!("failed encoding followup depth: {err}"))
        })?;
        Ok((context.with_env(env), ws_state))
    }

    fn enforce_confinement(
        &self,
        ws_state: &DaemonWorkspaceState,
        input: &RawValue,
    ) -> Result<(), ToolError> {
        check_daemon_tool_confinement(
            ws_state,
            &self.state.home_memory,
            self.state.is_background_wake(),
            &self.tool_name,
            self.path_mode,
            input.get(),
        )
    }

    fn enforce_daemon_home_file_permissions(
        &self,
        ws_state: &DaemonWorkspaceState,
        raw_args: &str,
    ) -> Result<(), ToolError> {
        if self.path_mode != PathArgMode::MutatingRequired {
            return Ok(());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let Ok(parsed) = serde_json::from_str::<Value>(raw_args) else {
                return Ok(());
            };
            let Some(requested) = extract_requested_path(&parsed) else {
                return Ok(());
            };
            let cwd = ws_state.snapshot.cwd();
            let kind = self.state.home_memory.classify_tool_path(cwd, requested);
            if !matches!(
                kind,
                DaemonHomePathKind::PersonalNotes | DaemonHomePathKind::Instructions
            ) {
                return Ok(());
            }
            let Some(target_path) = self
                .state
                .home_memory
                .resolve_tool_physical_path(cwd, requested)
            else {
                return Ok(());
            };
            if let Ok(meta) = std::fs::symlink_metadata(&target_path)
                && !meta.file_type().is_symlink()
                && meta.is_file()
            {
                let mode = meta.permissions().mode() & 0o777;
                if mode != 0o600 {
                    std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o600))
                        .map_err(|err| {
                            ToolError::Execution(format!(
                                "failed enforcing 0600 permissions on {}: {err}",
                                target_path.display()
                            ))
                        })?;
                }
            }
            if kind == DaemonHomePathKind::PersonalNotes {
                let notes_canon = std::fs::canonicalize(self.state.home_memory.notes_dir())
                    .unwrap_or_else(|_| self.state.home_memory.notes_dir());
                let mut cursor = target_path.parent();
                while let Some(dir) = cursor {
                    if dir == notes_canon || !dir.starts_with(&notes_canon) {
                        break;
                    }
                    if let Ok(dir_meta) = std::fs::symlink_metadata(dir)
                        && !dir_meta.file_type().is_symlink()
                        && dir_meta.is_dir()
                        && (dir_meta.permissions().mode() & 0o777) != 0o700
                    {
                        let _ =
                            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
                    }
                    cursor = dir.parent();
                }
            }
        }
        #[cfg(not(unix))]
        let _ = (ws_state, raw_args);
        Ok(())
    }
}

#[async_trait]
impl Tool for DaemonBoundTool {
    fn spec(&self) -> ToolSpec {
        self.inner.spec()
    }

    fn model_only(&self) -> bool {
        self.inner.model_only()
    }

    fn reaches_tools(&self) -> bool {
        self.inner.reaches_tools()
    }

    fn structured_output(&self, result: &ToolResult) -> Option<Arc<RawValue>> {
        self.inner.structured_output(result)
    }

    fn prepare_loadout(&self, loadout: &ToolLoadout) -> ToolLoadoutChanges {
        self.inner.prepare_loadout(loadout)
    }

    async fn prepare_arguments(
        &self,
        context: &ToolContext,
        input: Arc<RawValue>,
    ) -> Result<Arc<RawValue>, ToolError> {
        let (rebound, ws_state) = self.rebind_context(context.clone())?;
        let prepared = self.inner.prepare_arguments(&rebound, input).await?;
        self.enforce_confinement(&ws_state, &prepared)?;
        Ok(prepared)
    }

    fn validate_arguments(&self, input: &Arc<RawValue>) -> Result<(), ToolError> {
        self.inner.validate_arguments(input)
    }

    async fn execute(
        &self,
        context: ToolContext,
        tool_call_id: ToolCallId,
        input: Arc<RawValue>,
        updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        let (rebound, ws_state) = self.rebind_context(context)?;
        self.enforce_confinement(&ws_state, &input)?;
        let result = self
            .inner
            .execute(rebound, tool_call_id, Arc::clone(&input), updates)
            .await?;
        self.enforce_daemon_home_file_permissions(&ws_state, input.get())?;
        Ok(result)
    }
}

/// Delegates `schedule` tool calls to a fresh [`SchedulePlugin`] tool bound to the session's
/// live [`DaemonSessionState`] `cwd` (supporting `workspace_enter` mid-session promotions).
pub(super) struct DaemonDynamicScheduleTool {
    prototype: Arc<dyn Tool>,
    state: Arc<DaemonSessionState>,
}

impl DaemonDynamicScheduleTool {
    pub(super) fn new(state: Arc<DaemonSessionState>) -> Result<Self, CoreError> {
        let initial_cwd = state.active_cwd();
        let prototype = build_schedule_tool_for_cwd(
            &initial_cwd,
            &state.agent_dir,
            state.is_project_trusted(),
        )?;
        Ok(Self { prototype, state })
    }
}

fn build_schedule_tool_for_cwd(
    cwd: &Path,
    agent_dir: &Path,
    project_trusted: bool,
) -> Result<Arc<dyn Tool>, CoreError> {
    let options = ScheduleOptions::new(cwd, agent_dir, project_trusted)
        .with_daemon_socket_probe(agent_dir.join("daemon").join("daemon.sock"));
    let (_driver, registries) =
        RegistriesBuilder::new().register_plugins(vec![Arc::new(SchedulePlugin::new(options))])?;
    registries
        .tool("schedule")
        .ok_or_else(|| CoreError::ToolNotFound("schedule".to_owned()))
}

#[async_trait]
impl Tool for DaemonDynamicScheduleTool {
    fn spec(&self) -> ToolSpec {
        self.prototype.spec()
    }

    fn validate_arguments(&self, input: &Arc<RawValue>) -> Result<(), ToolError> {
        self.prototype.validate_arguments(input)
    }

    async fn execute(
        &self,
        context: ToolContext,
        tool_call_id: ToolCallId,
        input: Arc<RawValue>,
        updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        let live_cwd = self.state.active_cwd();
        let tool = build_schedule_tool_for_cwd(
            &live_cwd,
            &self.state.agent_dir,
            self.state.is_project_trusted(),
        )
        .map_err(|err| ToolError::Execution(err.to_string()))?;
        tool.execute(context, tool_call_id, input, updates).await
    }
}
