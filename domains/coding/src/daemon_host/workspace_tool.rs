use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use pi_core::{ToolCallId, ToolExecutionMode, ToolResult, ToolSpec};
use pi_daemon::{AccessProfile, RunOutboxContext};
use pi_plugin::{Tool, ToolContext, ToolError, ToolUpdateSink};
use pi_plugin_workspace::{
    NamedWorkspacePreset, WORKSPACES_FILE_NAME, WorkspaceContextFile, WorkspacesDocument,
    discover_workspace_context_files, resolve_preset_instructions, resolve_preset_spec,
};
use pi_workspace::{
    CodingHostContext, WorkspaceRoot, WorkspaceRootOwnership, WorkspaceSnapshot, WorkspaceSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};

use crate::{ProjectTrustEvaluation, ProjectTrustService};

use super::worktrees::{ManagedWorktree, ManagedWorktreeService};

/// Canonical tool identifier for [`WorkspaceEnterTool`].
pub const WORKSPACE_ENTER_TOOL_NAME: &str = "workspace_enter";

/// Target workspace access mode requested by [`WorkspaceEnterTool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceEnterMode {
    ReadOnly,
    IsolatedWorktree,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceEnterArgs {
    workspace: String,
    mode: WorkspaceEnterMode,
}

impl WorkspaceEnterArgs {
    fn parse(raw: &RawValue) -> Result<Self, ToolError> {
        let parsed: Self = serde_json::from_str(raw.get())
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        if parsed.workspace.trim().is_empty() {
            return Err(ToolError::InvalidArguments(
                "workspace_enter `workspace` must not be empty".to_owned(),
            ));
        }
        Ok(parsed)
    }
}

/// Persisted sidecar recording a daemon session's active workspace promotion across `idle_ttl` evictions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersistedDaemonWorkspaceState {
    pub workspace_name: String,
    pub mode: WorkspaceEnterMode,
    pub active_cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_repo_root: Option<PathBuf>,
    pub spec: WorkspaceSpec,
    pub confine_to_roots: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<ManagedWorktree>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowlisted_build_commands: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct DaemonWorkspaceState {
    pub workspace_name: Option<String>,
    pub mode: Option<WorkspaceEnterMode>,
    pub snapshot: WorkspaceSnapshot,
    pub confine_to_roots: bool,
    pub worktree: Option<ManagedWorktree>,
    pub workspace_instructions: Option<WorkspaceContextFile>,
    pub context_files: Vec<WorkspaceContextFile>,
}

pub(crate) fn evaluate_repo_resource_trust(
    project_trust: &ProjectTrustService,
    repo_root: &Path,
) -> bool {
    matches!(
        project_trust.evaluate_resource_access(repo_root),
        Ok(ProjectTrustEvaluation::Known(true))
    )
}

pub(crate) struct DaemonSessionState {
    pub agent_dir: PathBuf,
    pub project_trust: ProjectTrustService,
    project_trusted: AtomicBool,
    pub is_guest_oncall: bool,
    pub base_allowlisted_build_commands: Vec<String>,
    pub session_id_hint: RwLock<Option<String>>,
    pub state_sidecar_path: Option<PathBuf>,
    pub workspace: RwLock<DaemonWorkspaceState>,
    pub access_profile: Arc<RwLock<AccessProfile>>,
    pub run_outbox_context: RwLock<Option<RunOutboxContext>>,
    pub chain_depth: AtomicU32,
}

impl DaemonSessionState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        agent_dir: PathBuf,
        project_trust: ProjectTrustService,
        initial_project_trusted: bool,
        initial_workspace: DaemonWorkspaceState,
        initial_access_profile: AccessProfile,
        base_allowlisted_build_commands: Vec<String>,
        state_sidecar_path: Option<PathBuf>,
    ) -> Self {
        let is_guest_oncall = initial_access_profile.is_guest_oncall();
        Self {
            agent_dir,
            project_trust,
            project_trusted: AtomicBool::new(initial_project_trusted),
            is_guest_oncall,
            base_allowlisted_build_commands,
            session_id_hint: RwLock::new(None),
            state_sidecar_path,
            workspace: RwLock::new(initial_workspace),
            access_profile: Arc::new(RwLock::new(initial_access_profile)),
            run_outbox_context: RwLock::new(None),
            chain_depth: AtomicU32::new(0),
        }
    }

    pub(crate) fn is_project_trusted(&self) -> bool {
        self.project_trusted.load(Ordering::Acquire)
    }

    pub(crate) fn set_project_trusted(&self, trusted: bool) {
        self.project_trusted.store(trusted, Ordering::Release);
    }

    pub(crate) fn host_context(&self) -> CodingHostContext {
        CodingHostContext::new(&self.agent_dir, self.is_project_trusted())
    }

    pub(crate) fn active_cwd(&self) -> PathBuf {
        self.workspace
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot
            .cwd()
            .to_path_buf()
    }

    pub(crate) fn active_workspace_name(&self) -> Option<String> {
        self.workspace
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .workspace_name
            .clone()
    }

    pub(crate) fn set_session_id_hint(&self, session_id: String) {
        if !session_id.trim().is_empty() {
            *self
                .session_id_hint
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session_id);
        }
    }

    pub(crate) fn session_id_hint(&self) -> Option<String> {
        self.session_id_hint
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set_run_context(&self, run_ctx: Option<RunOutboxContext>, chain_depth: u32) {
        *self
            .run_outbox_context
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = run_ctx;
        self.chain_depth.store(chain_depth, Ordering::SeqCst);
    }

    pub(crate) fn set_background_wake(&self, is_background_wake: bool) {
        if self.is_guest_oncall {
            return;
        }
        let mut profile = self
            .access_profile
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let updated = profile.clone().with_background_wake(is_background_wake);
        *profile = updated;
    }

    pub(crate) fn current_run_context(&self) -> Option<RunOutboxContext> {
        self.run_outbox_context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Returns canonicalizable attachment root allowlist for Owner sessions
    /// (`[active_workspace_roots..., <agent_dir>/daemon/attachments, std::env::temp_dir()]`),
    /// or an empty list for `GuestOncall` sessions.
    pub(crate) fn allowed_attachment_roots(&self) -> Vec<PathBuf> {
        let profile_is_guest = self
            .access_profile
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_guest_oncall();
        if self.is_guest_oncall || profile_is_guest {
            return Vec::new();
        }
        let ws_state = self
            .workspace
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut roots = Vec::new();
        let mut push_unique = |path: PathBuf| {
            if !roots.iter().any(|existing| existing == &path) {
                roots.push(path);
            }
        };
        push_unique(ws_state.snapshot.cwd().to_path_buf());
        for root in ws_state.snapshot.roots() {
            push_unique(root.path.clone());
        }
        if let Some(ref wt) = ws_state.worktree {
            push_unique(wt.worktree_path.clone());
        }
        push_unique(self.agent_dir.join("daemon").join("attachments"));
        push_unique(std::env::temp_dir());
        roots
    }

    /// Returns the live [`RunOutboxContext`] synchronized with any active `workspace_enter`
    /// workspace promotion and attachment root allowlist so tools and
    /// [`pi_daemon::ApprovalGatePlugin`] observe live `workspace`, `allowed_attachment_roots`,
    /// `agent_dir`, and `now_ms` across warm cached wakes and mid-turn promotions.
    pub(crate) fn effective_run_context(&self) -> Option<RunOutboxContext> {
        let mut ctx = self.current_run_context()?;
        if self.is_guest_oncall || ctx.access_profile().is_guest_oncall() {
            ctx = ctx.with_allowed_attachment_roots(Vec::new());
        } else {
            if let Some(active_ws) = self.active_workspace_name() {
                ctx = ctx.with_workspace(active_ws);
            }
            ctx = ctx
                .with_allowed_attachment_roots(self.allowed_attachment_roots())
                .with_agent_dir(self.agent_dir.clone());
        }
        Some(ctx)
    }

    pub(crate) fn effective_now_ms(&self) -> i64 {
        self.current_run_context()
            .map_or_else(pi_utils::time::unix_timestamp_ms, |ctx| {
                ctx.now_ms_or_wall_clock()
            })
    }

    pub(crate) fn current_chain_depth(&self) -> u32 {
        self.chain_depth.load(Ordering::SeqCst)
    }

    pub(crate) fn apply_persisted(&self, persisted: &PersistedDaemonWorkspaceState) {
        if self.is_guest_oncall {
            return;
        }
        let source_root = persisted
            .source_repo_root
            .as_deref()
            .or_else(|| persisted.worktree.as_ref().map(|wt| wt.repo_root.as_path()))
            .unwrap_or(persisted.active_cwd.as_path());
        self.set_project_trusted(evaluate_repo_resource_trust(
            &self.project_trust,
            source_root,
        ));

        let context_files = discover_workspace_context_files(&persisted.spec);
        let workspace_instructions =
            self.load_preset_instructions_best_effort(&persisted.workspace_name);
        {
            let mut ws = self
                .workspace
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *ws = DaemonWorkspaceState {
                workspace_name: Some(persisted.workspace_name.clone()),
                mode: Some(persisted.mode),
                snapshot: persisted.spec.clone().snapshot(),
                confine_to_roots: persisted.confine_to_roots,
                worktree: persisted.worktree.clone(),
                workspace_instructions,
                context_files,
            };
        }
        let merged_allowlist = merge_allowlisted_commands(
            &self.base_allowlisted_build_commands,
            &persisted.allowlisted_build_commands,
        );
        let mut profile = self
            .access_profile
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let is_background_wake = profile.is_background_wake();
        *profile = AccessProfile::Owner {
            in_isolated_worktree: persisted.mode == WorkspaceEnterMode::IsolatedWorktree,
            allowlisted_build_commands: merged_allowlist,
            is_background_wake,
        };
    }

    fn load_preset_instructions_best_effort(
        &self,
        workspace_name: &str,
    ) -> Option<WorkspaceContextFile> {
        let path = self.agent_dir.join(WORKSPACES_FILE_NAME);
        let doc = WorkspacesDocument::load_file(&path).ok().flatten()?;
        let preset = doc.get(workspace_name)?;
        resolve_preset_instructions(preset, &self.agent_dir).0
    }
}

pub(crate) fn read_persisted_workspace_state(
    path: &Path,
) -> Result<Option<PersistedDaemonWorkspaceState>, String> {
    match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str::<PersistedDaemonWorkspaceState>(&raw)
            .map(Some)
            .map_err(|err| format!("corrupt daemon session state {}: {err}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("failed to read {}: {err}", path.display())),
    }
}

fn write_persisted_workspace_state(
    path: &Path,
    state: &PersistedDaemonWorkspaceState,
) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("invalid session state path: {}", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|err| format!("failed to serialize daemon session state: {err}"))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|err| format!("failed to create temp file in {}: {err}", parent.display()))?;
    temp.write_all(&bytes)
        .map_err(|err| format!("failed to write temp session state: {err}"))?;
    temp.flush()
        .map_err(|err| format!("failed to flush temp session state: {err}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = temp
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600));
    }
    temp.persist(path)
        .map_err(|err| format!("failed to persist {}: {}", path.display(), err.error))?;
    Ok(())
}

/// Owner-only daemon tool `workspace_enter` promoting a session from personal home
/// (`<agent_dir>/daemon/home/`) into a configured repository (`read_only` or `isolated_worktree`).
#[derive(Clone)]
pub struct WorkspaceEnterTool {
    state: Arc<DaemonSessionState>,
    worktrees: ManagedWorktreeService,
    extra_presets: Arc<BTreeMap<String, NamedWorkspacePreset>>,
}

impl WorkspaceEnterTool {
    pub(crate) fn new(
        state: Arc<DaemonSessionState>,
        worktrees: ManagedWorktreeService,
        extra_presets: Arc<BTreeMap<String, NamedWorkspacePreset>>,
    ) -> Self {
        Self {
            state,
            worktrees,
            extra_presets,
        }
    }

    fn resolve_preset(&self, requested: &str) -> Result<NamedWorkspacePreset, ToolError> {
        let name = requested.trim();
        if let Some(preset) = self.extra_presets.get(name) {
            return Ok(preset.clone());
        }
        if name == "default"
            && let Some(preset) = self.extra_presets.values().find(|entry| entry.default)
        {
            return Ok(preset.clone());
        }

        let workspaces_path = self.state.agent_dir.join(WORKSPACES_FILE_NAME);
        let doc = WorkspacesDocument::load_file(&workspaces_path)
            .map_err(|err| ToolError::Execution(err.to_string()))?
            .ok_or_else(|| {
                ToolError::Execution(format!(
                    "cannot resolve workspace {name:?}: {} does not exist",
                    workspaces_path.display()
                ))
            })?;
        doc.resolve(name)
            .cloned()
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))
    }

    fn resolve_session_id(&self, context: &ToolContext) -> String {
        if let Ok(id) = context.session.id()
            && !id.trim().is_empty()
        {
            return id;
        }
        if let Some(hint) = self.state.session_id_hint()
            && !hint.trim().is_empty()
        {
            return hint;
        }
        "daemon-session".to_owned()
    }
}

#[async_trait]
impl Tool for WorkspaceEnterTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: WORKSPACE_ENTER_TOOL_NAME.into(),
            label: "Enter Workspace".into(),
            description: "Bind this daemon session to a configured workspace from `workspaces.json`. Use `read_only` to inspect the primary checkout without modification, or `isolated_worktree` to lazily create/reuse a dedicated Git worktree (`pi/<short-id>`) where edits and allowlisted build commands are pre-authorized.".into(),
            parameters: pi_core::json::parse_raw_value(
                &serde_json::to_vec(&json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["workspace", "mode"],
                    "properties": {
                        "workspace": {
                            "type": "string",
                            "description": "Workspace name declared in `workspaces.json` (or `\"default\"`)."
                        },
                        "mode": {
                            "type": "string",
                            "enum": ["read_only", "isolated_worktree"],
                            "description": "Target workspace mode (`read_only` or `isolated_worktree`)."
                        }
                    }
                }))
                .expect("serialize workspace_enter schema"),
            )
            .expect("parse workspace_enter schema"),
            execution_mode: ToolExecutionMode::Sequential,
            prompt_snippet: Some(
                "Enter a configured workspace (`read_only` or `isolated_worktree`) before inspecting or editing repository code"
                    .into(),
            ),
            prompt_guidelines: vec![
                "Keep general Q&A in personal home without calling `workspace_enter`. Call `workspace_enter` with `isolated_worktree` before editing repository files so the user's primary checkout stays clean.".into(),
            ],
        }
    }

    fn validate_arguments(&self, input: &Arc<RawValue>) -> Result<(), ToolError> {
        WorkspaceEnterArgs::parse(input).map(|_| ())
    }

    async fn execute(
        &self,
        context: ToolContext,
        _tool_call_id: ToolCallId,
        input: Arc<RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        if self.state.is_guest_oncall
            || self
                .state
                .access_profile
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_guest_oncall()
        {
            return Err(ToolError::Execution(
                "workspace_enter is not permitted in GuestOncall sessions".to_owned(),
            ));
        }

        let args = WorkspaceEnterArgs::parse(&input)?;
        let preset = self.resolve_preset(&args.workspace)?;
        let base_spec = resolve_preset_spec(&preset, &self.state.agent_dir)
            .map_err(|err| ToolError::Execution(err.to_string()))?;
        let source_repo_root = base_spec.cwd().to_path_buf();
        let repo_trusted =
            evaluate_repo_resource_trust(&self.state.project_trust, &source_repo_root);
        let session_id = self.resolve_session_id(&context);

        let (target_spec, managed_worktree) = match args.mode {
            WorkspaceEnterMode::ReadOnly => (base_spec, None),
            WorkspaceEnterMode::IsolatedWorktree => {
                let worktrees = self.worktrees.clone();
                let preset_name = preset.name.clone();
                let source_cwd = source_repo_root.clone();
                let base_ref = preset.base_ref.clone();
                let sid = session_id.clone();
                let wt = tokio::task::spawn_blocking(move || {
                    worktrees.ensure_worktree(&preset_name, &source_cwd, base_ref.as_deref(), &sid)
                })
                .await
                .map_err(|err| ToolError::Execution(format!("worktree worker panicked: {err}")))?
                .map_err(ToolError::Execution)?;

                let spec =
                    build_isolated_worktree_spec(&base_spec, &wt).map_err(ToolError::Execution)?;
                (spec, Some(wt))
            }
        };

        let (workspace_instructions, _warning) =
            resolve_preset_instructions(&preset, &self.state.agent_dir);
        let context_files = discover_workspace_context_files(&target_spec);
        let merged_allowlist = merge_allowlisted_commands(
            &self.state.base_allowlisted_build_commands,
            &preset.allowlisted_build_commands,
        );

        let persisted = PersistedDaemonWorkspaceState {
            workspace_name: preset.name.clone(),
            mode: args.mode,
            active_cwd: target_spec.cwd().to_path_buf(),
            source_repo_root: Some(source_repo_root),
            spec: target_spec.clone(),
            confine_to_roots: true,
            worktree: managed_worktree.clone(),
            allowlisted_build_commands: preset.allowlisted_build_commands.clone(),
        };
        if let Some(ref sidecar_path) = self.state.state_sidecar_path {
            write_persisted_workspace_state(sidecar_path, &persisted)
                .map_err(ToolError::Execution)?;
        }

        self.state.set_project_trusted(repo_trusted);
        {
            let mut ws = self
                .state
                .workspace
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *ws = DaemonWorkspaceState {
                workspace_name: Some(preset.name.clone()),
                mode: Some(args.mode),
                snapshot: target_spec.clone().snapshot(),
                confine_to_roots: true,
                worktree: managed_worktree.clone(),
                workspace_instructions: workspace_instructions.clone(),
                context_files: context_files.clone(),
            };
        }
        let updated_attachment_roots = self.state.allowed_attachment_roots();
        {
            let mut run_ctx_guard = self
                .state
                .run_outbox_context
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing_ctx) = run_ctx_guard.take() {
                *run_ctx_guard = Some(
                    existing_ctx
                        .with_workspace(preset.name.clone())
                        .with_allowed_attachment_roots(updated_attachment_roots)
                        .with_agent_dir(self.state.agent_dir.clone()),
                );
            }
        }
        {
            let mut profile = self
                .state
                .access_profile
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let is_background_wake = profile.is_background_wake();
            *profile = AccessProfile::Owner {
                in_isolated_worktree: args.mode == WorkspaceEnterMode::IsolatedWorktree,
                allowlisted_build_commands: merged_allowlist.clone(),
                is_background_wake,
            };
        }

        let active_cwd = target_spec.cwd().to_path_buf();
        let mut summary_lines = match &managed_worktree {
            Some(wt) => vec![
                format!(
                    "Entered workspace `{}` in isolated worktree mode.",
                    preset.name
                ),
                format!("Working directory: {}", wt.worktree_path.display()),
                format!(
                    "Branch: {} (based on {} @ {})",
                    wt.branch, wt.base_ref, wt.base_commit
                ),
            ],
            None => vec![
                format!("Entered workspace `{}` in read-only mode.", preset.name),
                format!("Working directory: {}", active_cwd.display()),
            ],
        };
        if !merged_allowlist.is_empty() && args.mode == WorkspaceEnterMode::IsolatedWorktree {
            summary_lines.push(format!(
                "Allowlisted build commands: {}",
                merged_allowlist.join(", ")
            ));
        }
        if let Some(instr) = &workspace_instructions {
            summary_lines.push(format!(
                "\nWorkspace instructions ({}):\n{}",
                instr.path.display(),
                instr.content
            ));
        }
        for file in &context_files {
            summary_lines.push(format!(
                "\nContext file ({}):\n{}",
                file.path.display(),
                file.content
            ));
        }

        let structured_json = serde_json::to_vec(&json!({
            "workspace": preset.name,
            "mode": args.mode,
            "cwd": active_cwd,
            "branch": managed_worktree.as_ref().map(|wt| wt.branch.as_str()),
            "baseRef": managed_worktree.as_ref().map(|wt| wt.base_ref.as_str()),
            "baseCommit": managed_worktree.as_ref().map(|wt| wt.base_commit.as_str()),
        }))
        .map_err(|err| ToolError::Execution(err.to_string()))?;
        let structured = pi_core::json::parse_raw_value(&structured_json)?;

        let mut result = ToolResult::text(summary_lines.join("\n"));
        result.structured_content = Some(structured);
        Ok(result)
    }
}

fn build_isolated_worktree_spec(
    base_spec: &WorkspaceSpec,
    wt: &ManagedWorktree,
) -> Result<WorkspaceSpec, String> {
    let primary_id = base_spec.primary_root_id().clone();
    let mut primary = WorkspaceRoot::external(
        primary_id.as_str(),
        wt.workspace_name.clone(),
        wt.worktree_path.clone(),
    );
    primary.ownership = WorkspaceRootOwnership::ManagedWorktree {
        source_root: base_spec.cwd().to_path_buf(),
    };
    let mut roots = vec![primary];
    for root in base_spec.roots() {
        if root.id != primary_id {
            roots.push(root.clone());
        }
    }
    WorkspaceSpec::new(roots, primary_id, wt.worktree_path.clone()).map_err(|err| err.to_string())
}

pub(crate) fn merge_allowlisted_commands(base: &[String], extra: &[String]) -> Vec<String> {
    let mut merged = Vec::new();
    for item in base.iter().chain(extra.iter()) {
        let trimmed = item.trim();
        if !trimmed.is_empty() && !merged.iter().any(|existing| existing == trimmed) {
            merged.push(trimmed.to_owned());
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use pi_settings::DefaultProjectTrust;
    use pi_workspace::WorkspaceRootId;

    use super::*;

    #[test]
    fn build_isolated_worktree_spec_preserves_custom_primary_root_id_without_secondary_collision() {
        let temp = tempfile::tempdir().unwrap();
        let app_root = temp.path().join("app");
        let secondary_named_primary = temp.path().join("secondary");
        let wt_dir = temp.path().join("wt");
        fs::create_dir_all(&app_root).unwrap();
        fs::create_dir_all(&secondary_named_primary).unwrap();
        fs::create_dir_all(&wt_dir).unwrap();

        let base_spec = WorkspaceSpec::new(
            vec![
                WorkspaceRoot::external("app-main", "app", &app_root),
                WorkspaceRoot::external("primary", "shared", &secondary_named_primary),
            ],
            WorkspaceRootId::new("app-main"),
            &app_root,
        )
        .unwrap();
        let wt = ManagedWorktree {
            workspace_name: "app".to_owned(),
            session_id: "s-1".to_owned(),
            short_session_id: "s-1".to_owned(),
            repo_root: app_root,
            worktree_path: wt_dir.clone(),
            branch: "pi/s-1".to_owned(),
            base_ref: "main".to_owned(),
            base_commit: "deadbeef".to_owned(),
            created_at_ms: 1_000,
            last_accessed_at_ms: 1_000,
        };

        let isolated = build_isolated_worktree_spec(&base_spec, &wt)
            .expect("must not collide when a secondary root uses ID `primary`");
        assert_eq!(
            isolated.primary_root_id(),
            &WorkspaceRootId::new("app-main")
        );
        assert_eq!(isolated.cwd(), wt_dir.as_path());
        assert_eq!(isolated.roots().len(), 2);
    }

    #[test]
    fn apply_persisted_recomputes_project_trust_from_source_repository_root() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        let home_dir = agent_dir.join("daemon/home");
        let untrusted_repo = temp.path().join("untrusted");
        let trusted_repo = temp.path().join("trusted");
        let wt_dir = agent_dir.join("daemon/worktrees/ws/s1");
        for dir in [&home_dir, &untrusted_repo, &trusted_repo, &wt_dir] {
            fs::create_dir_all(dir).unwrap();
        }

        let (trust, _rx) =
            ProjectTrustService::new(&agent_dir, None, false, DefaultProjectTrust::Ask).unwrap();
        trust.save_decision(&trusted_repo, true).unwrap();

        let state = DaemonSessionState::new(
            agent_dir,
            trust,
            true,
            DaemonWorkspaceState {
                workspace_name: None,
                mode: None,
                snapshot: WorkspaceSpec::from_cwd(&home_dir).snapshot(),
                confine_to_roots: false,
                worktree: None,
                workspace_instructions: None,
                context_files: Vec::new(),
            },
            AccessProfile::owner(),
            Vec::new(),
            None,
        );

        let wt_spec = WorkspaceSpec::from_cwd(&wt_dir);
        state.apply_persisted(&PersistedDaemonWorkspaceState {
            workspace_name: "untrusted".to_owned(),
            mode: WorkspaceEnterMode::IsolatedWorktree,
            active_cwd: wt_dir.clone(),
            source_repo_root: Some(untrusted_repo),
            spec: wt_spec.clone(),
            confine_to_roots: true,
            worktree: None,
            allowlisted_build_commands: Vec::new(),
        });
        assert!(!state.is_project_trusted());

        state.apply_persisted(&PersistedDaemonWorkspaceState {
            workspace_name: "trusted".to_owned(),
            mode: WorkspaceEnterMode::IsolatedWorktree,
            active_cwd: wt_dir,
            source_repo_root: Some(trusted_repo),
            spec: wt_spec,
            confine_to_roots: true,
            worktree: None,
            allowlisted_build_commands: Vec::new(),
        });
        assert!(state.is_project_trusted());
    }

    #[test]
    fn effective_run_context_updates_allowed_attachment_roots_for_owner_and_stays_empty_for_guest()
    {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        let home_dir = agent_dir.join("daemon/home");
        let wt_dir = agent_dir.join("daemon/worktrees/ws/s1");
        let secondary_dir = temp.path().join("secondary");
        for dir in [&home_dir, &wt_dir, &secondary_dir] {
            fs::create_dir_all(dir).unwrap();
        }

        let (trust, _rx) =
            ProjectTrustService::new(&agent_dir, None, false, DefaultProjectTrust::Ask).unwrap();

        let owner_state = DaemonSessionState::new(
            agent_dir.clone(),
            trust.clone(),
            false,
            DaemonWorkspaceState {
                workspace_name: None,
                mode: None,
                snapshot: WorkspaceSpec::from_cwd(&home_dir).snapshot(),
                confine_to_roots: false,
                worktree: None,
                workspace_instructions: None,
                context_files: Vec::new(),
            },
            AccessProfile::owner(),
            Vec::new(),
            None,
        );
        let thread = pi_plugin::channel::ThreadKey::new("local-webhook", "dm-owner");
        owner_state.set_run_context(Some(RunOutboxContext::conversational(thread.clone())), 0);

        let before = owner_state.effective_run_context().unwrap();
        assert_eq!(before.agent_dir(), Some(agent_dir.as_path()));
        assert!(before.allowed_attachment_roots().contains(&home_dir));
        assert!(
            before
                .allowed_attachment_roots()
                .contains(&agent_dir.join("daemon").join("attachments"))
        );
        assert!(
            before
                .allowed_attachment_roots()
                .contains(&std::env::temp_dir())
        );
        assert!(!before.allowed_attachment_roots().contains(&wt_dir));

        let wt_spec = WorkspaceSpec::new(
            vec![
                WorkspaceRoot::external("primary", "ws", &wt_dir),
                WorkspaceRoot::external("secondary", "shared", &secondary_dir),
            ],
            WorkspaceRootId::new("primary"),
            &wt_dir,
        )
        .unwrap();
        owner_state.apply_persisted(&PersistedDaemonWorkspaceState {
            workspace_name: "ws".to_owned(),
            mode: WorkspaceEnterMode::IsolatedWorktree,
            active_cwd: wt_dir.clone(),
            source_repo_root: None,
            spec: wt_spec,
            confine_to_roots: true,
            worktree: None,
            allowlisted_build_commands: Vec::new(),
        });

        let after = owner_state.effective_run_context().unwrap();
        assert_eq!(after.workspace(), Some("ws"));
        assert!(after.allowed_attachment_roots().contains(&wt_dir));
        assert!(after.allowed_attachment_roots().contains(&secondary_dir));
        assert!(
            after
                .allowed_attachment_roots()
                .contains(&agent_dir.join("daemon").join("attachments"))
        );
        assert!(
            after
                .allowed_attachment_roots()
                .contains(&std::env::temp_dir())
        );

        let guest_state = DaemonSessionState::new(
            agent_dir,
            trust,
            false,
            DaemonWorkspaceState {
                workspace_name: Some("ws".to_owned()),
                mode: Some(WorkspaceEnterMode::ReadOnly),
                snapshot: WorkspaceSpec::from_cwd(&wt_dir).snapshot(),
                confine_to_roots: true,
                worktree: None,
                workspace_instructions: None,
                context_files: Vec::new(),
            },
            AccessProfile::guest_oncall("ws"),
            Vec::new(),
            None,
        );
        guest_state.set_run_context(
            Some(
                RunOutboxContext::conversational(thread)
                    .with_access_profile(AccessProfile::guest_oncall("ws")),
            ),
            0,
        );
        let guest_ctx = guest_state.effective_run_context().unwrap();
        assert!(
            guest_ctx.allowed_attachment_roots().is_empty(),
            "guest oncall allowed_attachment_roots must remain empty"
        );

        // Even on a cached owner state, a GuestOncall RunOutboxContext must fail closed with empty roots.
        owner_state.set_run_context(
            Some(
                RunOutboxContext::conversational(pi_plugin::channel::ThreadKey::new(
                    "local-webhook",
                    "group-mixed",
                ))
                .with_access_profile(AccessProfile::guest_oncall("ws")),
            ),
            0,
        );
        let mixed_guest_ctx = owner_state.effective_run_context().unwrap();
        assert!(
            mixed_guest_ctx.allowed_attachment_roots().is_empty(),
            "GuestOncall run context on cached owner state must fail closed with empty roots"
        );
    }
}
