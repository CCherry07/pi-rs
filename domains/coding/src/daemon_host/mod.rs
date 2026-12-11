mod host_impl;
mod workspace_tool;
mod worktrees;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use pi::MultiSessionManager;
use pi::session::{
    OpenSessionOptions, PiSession, PluginContextBinding, PromptOutcome, SessionGenerationOverlay,
    SessionInput, SessionRepository,
};
use pi_core::{
    ContentBlock, ImageContent, Message, PluginId, StopReason, ToolCallId, ToolResult, ToolSpec,
};
use pi_daemon::{
    AccessProfile, ApprovalGatePlugin, ApprovalService, ChannelThreadContextTool, DaemonError,
    DaemonStore, DueTimerJob, DueTimerSource, DurableInbox, DurableOutbox, FinalizeRunOutcome,
    GlobalTimerTicker, InboxClaim, NOTIFICATION_LEDGER_WINDOW_MS, OutboxSendTool, OutboxTarget,
    OwnerPermissionMode, PairingService, PermissionConfig, PermissionRuleSet, RulePersister,
    RunOutboxContext, TIMER_CHANNEL_ID, TaskCheckpoint, TimerRunOutcome, UnattendedPolicy,
    apply_chain_depth_to_environment, effective_chain_depth_for_claim,
    resume_prompt_for_approval_resolution,
};
use pi_js_plugin::JsPluginHost;
use pi_media::image::{ImagePolicy, detect_mime_type, process_image};
use pi_plugin::channel::{
    ChannelPluginDriver, ControlAction, InboundAttachment, InboundEnvelope, InboundKind, ThreadKey,
};
use pi_plugin::{
    AgentEndEvent, AgentPluginContext, BeforeAgentStartEvent, BeforeAgentStartPatch, CoreError,
    Plugin, PluginError, PresentationMode, RegisterContext, RegistriesBuilder,
    SessionExecutionOrigin, SessionPluginContext, SessionStartEvent, Tool, ToolCallBlock,
    ToolCallEvent, ToolCallPatch, ToolContext, ToolError, ToolLoadout, ToolLoadoutChanges,
    ToolResultEvent, ToolResultPatch, ToolUpdateSink,
};
use pi_plugin_bash::{BashToolOptions, ConfiguredBashPlugin};
use pi_plugin_edit::EditPlugin;
use pi_plugin_find::FindPlugin;
use pi_plugin_grep::ConfiguredGrepPlugin;
use pi_plugin_hashline_edit::HashlineEditPlugin;
use pi_plugin_ls::LsPlugin;
use pi_plugin_powershell::PowerShellPlugin;
use pi_plugin_read::ConfiguredReadPlugin;
use pi_plugin_schedule::{ScheduleOptions, SchedulePlugin, claim_due_jobs};
use pi_plugin_workspace::{
    NamedWorkspacePreset, WORKSPACES_FILE_NAME, WorkspacePathGuard, WorkspacesDocument,
    resolve_preset_cwd, resolve_preset_instructions, resolve_preset_spec,
    workspace_preset_metadata,
};
use pi_plugin_write::WritePlugin;
use pi_session_jsonl::JsonlSessionRepo;
use pi_settings::SettingsManager;
use pi_workspace::{CreateSessionOptionsWorkspaceExt, WorkspaceSpec, attach_coding_environment};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};

use crate::{
    Config, ProductSessionFactory, ProjectTrustEvaluation, ProjectTrustService, expand_tilde_path,
    jsonl_session_options,
};

pub use workspace_tool::{WORKSPACE_ENTER_TOOL_NAME, WorkspaceEnterMode, WorkspaceEnterTool};
pub use worktrees::{ManagedWorktree, ManagedWorktreeService};

use workspace_tool::{
    DaemonSessionState, DaemonWorkspaceState, evaluate_repo_resource_trust,
    merge_allowlisted_commands, read_persisted_workspace_state,
};
use worktrees::{ensure_private_dir, short_hex_hash};

/// Default idle eviction TTL for daemon-managed [`PiSession`]s (5 minutes).
pub const DEFAULT_DAEMON_SESSION_IDLE_TTL: Duration = Duration::from_secs(300);

const DAEMON_SESSION_PLUGIN_ID: &str = "pi-coding-daemon-session";

/// Coding-domain [`DueTimerSource`] scanning `<agent_dir>/schedule` and trusted project
/// `.pi/schedule` stores via [`pi_plugin_schedule::claim_due_jobs`], keeping per-job OS `flock`
/// handles alive inside [`DueTimerJob`] leases until [`GlobalTimerTicker::settle_claim`] runs.
#[derive(Clone)]
pub struct CodingTimerSource {
    agent_dir: PathBuf,
    configured_cwd: Option<PathBuf>,
    project_trust: ProjectTrustService,
    extra_project_store_roots: Vec<PathBuf>,
    extra_presets: BTreeMap<String, NamedWorkspacePreset>,
}

impl std::fmt::Debug for CodingTimerSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodingTimerSource")
            .field("agent_dir", &self.agent_dir)
            .field("configured_cwd", &self.configured_cwd)
            .field(
                "extra_project_store_roots",
                &self.extra_project_store_roots.len(),
            )
            .finish_non_exhaustive()
    }
}

impl CodingTimerSource {
    pub fn new(agent_dir: impl Into<PathBuf>, project_trust: ProjectTrustService) -> Self {
        Self {
            agent_dir: agent_dir.into(),
            configured_cwd: None,
            project_trust,
            extra_project_store_roots: Vec::new(),
            extra_presets: BTreeMap::new(),
        }
    }

    pub fn with_configured_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.configured_cwd = Some(cwd.into());
        self
    }

    pub fn with_project_store_root(mut self, store_root: impl Into<PathBuf>) -> Self {
        self.extra_project_store_roots.push(store_root.into());
        self
    }

    pub fn with_workspace_preset(mut self, preset: NamedWorkspacePreset) -> Self {
        self.extra_presets.insert(preset.name.clone(), preset);
        self
    }

    fn is_trusted_project(&self, cwd: &Path) -> bool {
        matches!(
            self.project_trust.evaluate_resource_access(cwd),
            Ok(ProjectTrustEvaluation::Known(true))
        )
    }

    fn collect_store_roots_and_preset_map(&self) -> (Vec<PathBuf>, BTreeMap<PathBuf, String>) {
        let mut seen = BTreeSet::new();
        let mut store_roots = Vec::new();
        let mut cwd_to_preset_name = BTreeMap::new();

        let mut push_unique = |root: PathBuf| {
            let key = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
            if seen.insert(key) {
                store_roots.push(root);
            }
        };

        // 1. Global `<agent_dir>/schedule` store.
        push_unique(self.agent_dir.join("schedule"));

        // 2. Explicit project schedule roots supplied by host/tests.
        for root in &self.extra_project_store_roots {
            push_unique(root.clone());
        }

        // 3. Configured workspace presets (`<agent_dir>/workspaces.json` + programmatic presets)
        //    whose project root is trusted for `.pi` resource access.
        let mut presets: Vec<NamedWorkspacePreset> = self.extra_presets.values().cloned().collect();
        if let Ok(Some(doc)) =
            WorkspacesDocument::load_file(&self.agent_dir.join(WORKSPACES_FILE_NAME))
        {
            presets.extend(doc.workspaces().iter().cloned());
        }
        for preset in presets {
            if let Ok(cwd) = resolve_preset_cwd(&preset, &self.agent_dir) {
                cwd_to_preset_name
                    .entry(cwd.clone())
                    .or_insert_with(|| preset.name.clone());
                if self.is_trusted_project(&cwd) {
                    push_unique(cwd.join(".pi").join("schedule"));
                }
            }
        }

        // 4. Optional startup `configured_cwd` if trusted.
        if let Some(ref cwd) = self.configured_cwd
            && cwd.is_dir()
            && self.is_trusted_project(cwd)
        {
            push_unique(cwd.join(".pi").join("schedule"));
        }

        (store_roots, cwd_to_preset_name)
    }
}

impl DueTimerSource for CodingTimerSource {
    fn claim_due(&self, now_ms: i64) -> Result<Vec<DueTimerJob>, DaemonError> {
        let (store_roots, cwd_to_preset_name) = self.collect_store_roots_and_preset_map();
        let mut due_jobs = Vec::new();

        for root in store_roots {
            let claims = claim_due_jobs(&root, now_ms).map_err(|err| {
                DaemonError::TransientStorage(format!(
                    "failed claiming due schedule jobs from {}: {err}",
                    root.display()
                ))
            })?;
            for claim in claims {
                let job_id = claim.job.id.clone();
                let job_name = claim.job.name.clone();
                let prompt = claim.job.prompt.clone();
                let run_id = claim.run.id.clone();
                let scheduled_at_ms = claim.run.scheduled_at;
                let chain_depth = claim.job.chain_depth;
                let canonical_job_cwd =
                    fs::canonicalize(&claim.job.cwd).unwrap_or_else(|_| claim.job.cwd.clone());
                let workspace_hint = cwd_to_preset_name.get(&canonical_job_cwd).cloned();

                due_jobs.push(
                    DueTimerJob::new(run_id, job_id, job_name, prompt)
                        .with_workspace_hint(workspace_hint)
                        .with_chain_depth(chain_depth)
                        .with_scheduled_at_ms(scheduled_at_ms)
                        .with_on_settle(move |outcome: TimerRunOutcome| {
                            let status = if outcome.timed_out {
                                pi_plugin_schedule::Status::TimedOut
                            } else if outcome.aborted {
                                pi_plugin_schedule::Status::Aborted
                            } else if outcome.error.is_some() {
                                pi_plugin_schedule::Status::Failed
                            } else {
                                pi_plugin_schedule::Status::Completed
                            };
                            claim
                                .finish(
                                    status,
                                    outcome.finished_at_ms,
                                    outcome.session_id,
                                    outcome.output,
                                    outcome.error,
                                )
                                .map_err(|err| {
                                    DaemonError::TransientStorage(format!(
                                        "failed settling schedule run record: {err}"
                                    ))
                                })
                        }),
                );
            }
        }

        Ok(due_jobs)
    }
}

/// Snapshot of an in-memory cached daemon session reported by [`CodingDaemonSessionRunner::active_sessions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveDaemonSessionInfo {
    pub thread: ThreadKey,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_file: Option<PathBuf>,
    pub active_cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_workspace: Option<String>,
    pub is_guest_oncall: bool,
    pub is_idle: bool,
    pub idle_for_ms: u64,
}

/// Summary returned after [`CodingDaemonSessionRunner::execute_claim`] completes one [`InboxClaim`].
#[derive(Debug, Clone)]
pub struct DaemonClaimOutcome {
    pub claim_id: String,
    pub thread: ThreadKey,
    pub session_id: String,
    pub session_file: Option<PathBuf>,
    pub active_cwd: PathBuf,
    pub active_workspace: Option<String>,
    pub assistant_text: Option<String>,
    pub finalize_outcome: FinalizeRunOutcome,
    pub diagnostics: Vec<String>,
    pub deferred_for_approval: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedThreadBinding {
    thread: ThreadKey,
    session_id: String,
    jsonl_path: PathBuf,
    is_guest_oncall: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathArgMode {
    None,
    OptionalDefaultCwd,
    ReadRequired,
    MutatingRequired,
}

fn check_daemon_tool_confinement(
    ws_state: &DaemonWorkspaceState,
    tool_name: &str,
    path_mode: PathArgMode,
    raw_args: &str,
) -> Result<(), ToolError> {
    if path_mode == PathArgMode::None && !ws_state.confine_to_roots {
        return Ok(());
    }
    let parsed: Value = serde_json::from_str(raw_args)
        .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;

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
                if let Some(requested) = parsed.get("path").and_then(Value::as_str)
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
            let requested = parsed.get("path").and_then(Value::as_str).unwrap_or(".");
            guard.check_path(requested).map(|_| ())
        }
        PathArgMode::ReadRequired | PathArgMode::MutatingRequired => {
            if let Some(requested) = parsed.get("path").and_then(Value::as_str) {
                guard.check_path(requested)?;
            }
            Ok(())
        }
    }
}

/// Wraps a [`Tool`] so every invocation dynamically rebinds `ToolContext` to the live
/// [`DaemonSessionState`] (`WorkspaceSnapshot`, `CodingHostContext`, `RunOutboxContext`,
/// and `FOLLOW_UP_DEPTH_METADATA_KEY`) and enforces symlink-safe [`WorkspacePathGuard`] confinement.
struct DaemonBoundTool {
    inner: Arc<dyn Tool>,
    tool_name: String,
    state: Arc<DaemonSessionState>,
    path_mode: PathArgMode,
}

impl DaemonBoundTool {
    fn new(inner: Arc<dyn Tool>, state: Arc<DaemonSessionState>, path_mode: PathArgMode) -> Self {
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
        check_daemon_tool_confinement(ws_state, &self.tool_name, self.path_mode, input.get())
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
        self.inner
            .execute(rebound, tool_call_id, input, updates)
            .await
    }
}

/// Delegates `schedule` tool calls to a fresh [`SchedulePlugin`] tool bound to the session's
/// live [`DaemonSessionState`] `cwd` (supporting `workspace_enter` mid-session promotions).
struct DaemonDynamicScheduleTool {
    prototype: Arc<dyn Tool>,
    state: Arc<DaemonSessionState>,
}

impl DaemonDynamicScheduleTool {
    fn new(state: Arc<DaemonSessionState>) -> Result<Self, CoreError> {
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

struct DaemonSessionPlugin {
    state: Arc<DaemonSessionState>,
    outbox: DurableOutbox,
    worktrees: ManagedWorktreeService,
    channel_driver: Option<Arc<ChannelPluginDriver>>,
    bound_thread: ThreadKey,
    extra_presets: Arc<BTreeMap<String, NamedWorkspacePreset>>,
    auto_resize_images: bool,
    has_hashline: bool,
    has_schedule: bool,
    bash_options: BashToolOptions,
}

#[pi_plugin::plugin]
impl Plugin for DaemonSessionPlugin {
    fn id(&self) -> PluginId {
        PluginId::new(DAEMON_SESSION_PLUGIN_ID)
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        // 1. Register `outbox_send` bound to the live `RunOutboxContext`.
        let outbox_tool: Arc<dyn Tool> = Arc::new(DaemonBoundTool::new(
            Arc::new(OutboxSendTool::new(self.outbox.clone())),
            Arc::clone(&self.state),
            PathArgMode::None,
        ));
        context.register_tool(outbox_tool)?;

        // 2. Register `channel_thread_context` when a `ChannelPluginDriver` is attached.
        if let Some(ref driver) = self.channel_driver {
            let raw_ctx_tool = if self.state.is_guest_oncall {
                ChannelThreadContextTool::new(Arc::clone(driver))
                    .with_locked_thread(self.bound_thread.clone())
            } else {
                ChannelThreadContextTool::new(Arc::clone(driver))
                    .with_default_thread(self.bound_thread.clone())
            };
            let ctx_tool: Arc<dyn Tool> = Arc::new(DaemonBoundTool::new(
                Arc::new(raw_ctx_tool),
                Arc::clone(&self.state),
                PathArgMode::None,
            ));
            context.register_tool(ctx_tool)?;
        }

        // 3. Register `workspace_enter` ONLY for Owner sessions (omitted in Guest Oncall).
        if !self.state.is_guest_oncall {
            let enter_tool: Arc<dyn Tool> = Arc::new(WorkspaceEnterTool::new(
                Arc::clone(&self.state),
                self.worktrees.clone(),
                Arc::clone(&self.extra_presets),
            ));
            context.register_tool(enter_tool)?;
        }

        // 4. Override builtin filesystem & shell tools with `DaemonBoundTool` wrappers so mid-turn
        //    `workspace_enter` promotions immediately rebind `cwd` / `WorkspaceSnapshot`, enforce
        //    symlink-safe `confine_to_roots`, and propagate `RunOutboxContext` + `chain_depth`.
        let mut builtin_plugins: Vec<Arc<dyn Plugin>> = vec![
            Arc::new(
                ConfiguredReadPlugin::new(self.auto_resize_images).with_hashline(self.has_hashline),
            ),
            Arc::new(ConfiguredGrepPlugin::new(self.has_hashline)),
            Arc::new(FindPlugin),
            Arc::new(LsPlugin),
        ];
        if !self.state.is_guest_oncall {
            builtin_plugins.push(Arc::new(WritePlugin));
            builtin_plugins.push(Arc::new(EditPlugin));
            builtin_plugins.push(Arc::new(ConfiguredBashPlugin::new(
                self.bash_options.clone(),
            )));
            builtin_plugins.push(Arc::new(PowerShellPlugin));
            if self.has_hashline {
                builtin_plugins.push(Arc::new(HashlineEditPlugin));
            }
        }
        let (_driver, builtin_registries) =
            RegistriesBuilder::new().register_plugins(builtin_plugins)?;

        let mut override_specs = vec![
            ("read", PathArgMode::ReadRequired),
            ("grep", PathArgMode::OptionalDefaultCwd),
            ("find", PathArgMode::OptionalDefaultCwd),
            ("ls", PathArgMode::OptionalDefaultCwd),
        ];
        if !self.state.is_guest_oncall {
            override_specs.extend([
                ("write", PathArgMode::MutatingRequired),
                ("edit", PathArgMode::MutatingRequired),
                ("bash", PathArgMode::None),
                ("powershell", PathArgMode::None),
            ]);
            if self.has_hashline {
                override_specs.push(("hashline_edit", PathArgMode::MutatingRequired));
            }
        }

        for (tool_name, path_mode) in override_specs {
            if let Some(inner_tool) = builtin_registries.tool(tool_name) {
                context.register_tool_override(Arc::new(DaemonBoundTool::new(
                    inner_tool,
                    Arc::clone(&self.state),
                    path_mode,
                )));
            }
        }

        if !self.state.is_guest_oncall && self.has_schedule {
            let dyn_schedule = DaemonDynamicScheduleTool::new(Arc::clone(&self.state))?;
            context.register_tool_override(Arc::new(DaemonBoundTool::new(
                Arc::new(dyn_schedule),
                Arc::clone(&self.state),
                PathArgMode::None,
            )));
        }

        Ok(())
    }

    async fn before_agent_start(
        &self,
        _context: AgentPluginContext,
        event: BeforeAgentStartEvent,
    ) -> Result<BeforeAgentStartPatch, PluginError> {
        let ws_state = self
            .state
            .workspace
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let run_ctx = self.state.current_run_context();
        let now_ms = run_ctx.as_ref().map_or_else(
            pi_utils::time::unix_timestamp_ms,
            RunOutboxContext::now_ms_or_wall_clock,
        );

        let mut sections = Vec::new();

        // 0. For Owner daemon sessions, guide tool choice toward direct read-only tools so
        //    routine inspection does not needlessly trip unattended `codemode` approvals.
        if !self.state.is_guest_oncall {
            sections.push(
                "## Unattended Daemon Execution Guidance\n\
                 - Prefer direct read-only tools (`read`, `grep`, `find`, `ls`, `workspace_enter`, and single or `&&`-chained read-only `bash` diagnostics such as `git status && git log -n 3`) for inspection and queries.\n\
                 - Avoid using `codemode` for routine read-only checks; `codemode` requires explicit owner approval in unattended daemon mode.\n\
                 - When inspecting or editing a repository before any workspace is entered, call `workspace_enter` with a configured preset (`read_only` for inspection, `isolated_worktree` for edits)."
                    .to_owned(),
            );
        }

        // 1. If an Owner session has promoted into a repository via `workspace_enter`, inject
        //    the live entered working directory, branch, and repository instructions per run.
        if !self.state.is_guest_oncall
            && let Some(ref ws_name) = ws_state.workspace_name
        {
            let mode_label = match ws_state.mode {
                Some(WorkspaceEnterMode::IsolatedWorktree) => "isolated_worktree",
                Some(WorkspaceEnterMode::ReadOnly) | None => "read_only",
            };
            let mut lines = vec![
                format!("## Active Entered Workspace (`{ws_name}` — `{mode_label}`)"),
                format!(
                    "Active working directory: {}",
                    ws_state.snapshot.cwd().display()
                ),
            ];
            if let Some(ref wt) = ws_state.worktree {
                lines.push(format!(
                    "Isolated Git worktree branch: `{}` (base `{}` @ `{}`)",
                    wt.branch, wt.base_ref, wt.base_commit
                ));
            }
            if let Some(ref instr) = ws_state.workspace_instructions {
                lines.push(format!(
                    "\nWorkspace instructions ({}):\n{}",
                    instr.path.display(),
                    instr.content
                ));
            }
            for ctx_file in &ws_state.context_files {
                lines.push(format!(
                    "\nContext file ({}):\n{}",
                    ctx_file.path.display(),
                    ctx_file.content
                ));
            }
            sections.push(lines.join("\n"));
        }

        // 2. Inject 48h rolling Outbox anti-nag notification ledger + `TaskCheckpoint`.
        let effective_workspace = ws_state.workspace_name.clone().or_else(|| {
            run_ctx
                .as_ref()
                .and_then(|ctx| ctx.workspace().map(str::to_owned))
        });
        let since_ms = now_ms.saturating_sub(NOTIFICATION_LEDGER_WINDOW_MS);
        if let Some(outbox_prompt) = self
            .outbox
            .recent_notifications_prompt(effective_workspace.as_deref(), since_ms)
        {
            sections.push(outbox_prompt);
        }

        if sections.is_empty() {
            return Ok(BeforeAgentStartPatch::default());
        }

        let suffix = sections.join("\n\n");
        let system_prompt = if event.system_prompt.is_empty() {
            suffix
        } else {
            format!("{}\n\n{suffix}", event.system_prompt)
        };
        Ok(BeforeAgentStartPatch {
            system_prompt: Some(system_prompt),
            ..BeforeAgentStartPatch::default()
        })
    }

    async fn tool_call(
        &self,
        _context: AgentPluginContext,
        event: ToolCallEvent,
    ) -> Result<ToolCallPatch, PluginError> {
        let ws_state = self
            .state
            .workspace
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let path_mode = match event.tool_call.name.as_str() {
            "read" => PathArgMode::ReadRequired,
            "write" | "edit" | "hashline_edit" => PathArgMode::MutatingRequired,
            "grep" | "find" | "ls" => PathArgMode::OptionalDefaultCwd,
            _ => return Ok(ToolCallPatch::default()),
        };
        if let Err(err) = check_daemon_tool_confinement(
            &ws_state,
            &event.tool_call.name,
            path_mode,
            event.validated_args.get(),
        ) {
            return Ok(ToolCallPatch {
                arguments: None,
                block: Some(ToolCallBlock {
                    reason: err.to_string(),
                    terminate: false,
                }),
            });
        }
        Ok(ToolCallPatch::default())
    }
}

/// Adapts [`ApprovalGatePlugin`] so warm cached [`PiSession`]s dynamically receive the live
/// per-wake [`RunOutboxContext`] (`now_ms`, `target`, `source_thread`, and promoted `workspace_enter`
/// `workspace`) via `AgentPluginContext::with_env` without requiring session reloads between wakes.
struct DaemonLiveApprovalGatePlugin {
    inner: ApprovalGatePlugin,
    state: Arc<DaemonSessionState>,
}

impl DaemonLiveApprovalGatePlugin {
    fn rebind_agent_context(&self, context: AgentPluginContext) -> AgentPluginContext {
        if let Some(live_run_ctx) = self.state.effective_run_context() {
            let env = context.env().clone().with_extension(live_run_ctx);
            context.with_env(env)
        } else {
            context
        }
    }
}

#[pi_plugin::plugin]
impl Plugin for DaemonLiveApprovalGatePlugin {
    fn id(&self) -> PluginId {
        self.inner.id()
    }

    async fn session_start(
        &self,
        context: &SessionPluginContext,
        event: &SessionStartEvent,
    ) -> Result<(), PluginError> {
        self.inner.session_start(context, event).await
    }

    async fn tool_call(
        &self,
        context: AgentPluginContext,
        event: ToolCallEvent,
    ) -> Result<ToolCallPatch, PluginError> {
        self.inner
            .tool_call(self.rebind_agent_context(context), event)
            .await
    }

    async fn tool_result(
        &self,
        context: AgentPluginContext,
        mut event: ToolResultEvent,
    ) -> Result<ToolResultPatch, PluginError> {
        let mode = self
            .state
            .workspace
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mode;
        if !self.state.is_guest_oncall && mode == Some(WorkspaceEnterMode::ReadOnly) {
            // In `read_only` mode, mutating file tools are synchronously blocked by
            // `DaemonSessionPlugin` rather than deferred for approval; exclude them from
            // sibling deferral lookahead so earlier read tools do not set `terminate = true`.
            let current_id = event.tool_call.id.clone();
            let mut saw_current = false;
            event.assistant_message.content.retain(|block| match block {
                ContentBlock::ToolCall(call) if call.id == current_id => {
                    saw_current = true;
                    true
                }
                ContentBlock::ToolCall(call)
                    if saw_current
                        && matches!(call.name.as_str(), "write" | "edit" | "hashline_edit") =>
                {
                    false
                }
                _ => true,
            });
        }
        self.inner
            .tool_result(self.rebind_agent_context(context), event)
            .await
    }

    async fn agent_end(
        &self,
        context: AgentPluginContext,
        event: AgentEndEvent,
    ) -> Result<(), PluginError> {
        self.inner
            .agent_end(self.rebind_agent_context(context), event)
            .await
    }
}

#[derive(Clone)]
struct CachedDaemonSession {
    thread: ThreadKey,
    session: PiSession,
    state: Arc<DaemonSessionState>,
    jsonl_path: PathBuf,
    is_guest_oncall: bool,
    use_subagent_origin: bool,
    last_target: OutboxTarget,
    last_active_at: Instant,
    diagnostics_reported: Arc<AtomicBool>,
}

/// Coding-domain daemon session runner executing [`InboxClaim`]s against `idle_ttl`-cached
/// [`PiSession`]s with lazy `workspace_enter` worktrees, Guest Oncall sandboxing, and native-only
/// JavaScript extension fallback.
pub struct CodingDaemonSessionRunner {
    base_config: Config,
    owner_config: Config,
    home_dir: PathBuf,
    sessions_dir: PathBuf,
    settings: SettingsManager,
    project_trust: ProjectTrustService,
    store: DaemonStore,
    pairing: PairingService,
    inbox: DurableInbox,
    outbox: DurableOutbox,
    approvals: ApprovalService,
    worktrees: ManagedWorktreeService,
    owner_manager: MultiSessionManager,
    guest_manager: MultiSessionManager,
    idle_ttl: Duration,
    timer_ticker: Option<GlobalTimerTicker>,
    channel_driver: Option<Arc<ChannelPluginDriver>>,
    js_plugin_host: Option<Arc<dyn JsPluginHost>>,
    mcp_oauth_host: Option<Arc<dyn pi_plugin_mcp::McpOAuthHost>>,
    permission_config: Arc<std::sync::RwLock<PermissionConfig>>,
    extra_readonly_tools: BTreeSet<String>,
    base_allowlisted_build_commands: Vec<String>,
    extra_presets: Arc<BTreeMap<String, NamedWorkspacePreset>>,
    cache: Mutex<HashMap<ThreadKey, CachedDaemonSession>>,
    session_id_to_thread: Mutex<HashMap<String, ThreadKey>>,
    adopted_locators: Mutex<HashMap<ThreadKey, PathBuf>>,
    live_event_sink: std::sync::RwLock<Option<pi_daemon::LiveEventSink>>,
}

impl std::fmt::Debug for CodingDaemonSessionRunner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let active_count = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        formatter
            .debug_struct("CodingDaemonSessionRunner")
            .field("home_dir", &self.home_dir)
            .field("sessions_dir", &self.sessions_dir)
            .field("idle_ttl", &self.idle_ttl)
            .field("active_sessions", &active_count)
            .finish_non_exhaustive()
    }
}

impl CodingDaemonSessionRunner {
    pub fn new(config: Config, store: DaemonStore) -> Result<Self, DaemonError> {
        let daemon_root = config.agent_dir.join("daemon");
        let home_dir = daemon_root.join("home");
        let sessions_dir = daemon_root.join("sessions");
        ensure_private_dir(&daemon_root).map_err(DaemonError::InsecurePath)?;
        ensure_private_dir(&home_dir).map_err(DaemonError::InsecurePath)?;
        ensure_private_dir(&sessions_dir).map_err(DaemonError::InsecurePath)?;

        let settings = SettingsManager::new(&config.agent_dir);
        let initial_settings = settings.load(&config.settings_context(false));
        let default_trust = initial_settings.default_project_trust();
        let initial_permission_config = Arc::new(std::sync::RwLock::new(
            permission_config_from_settings(&initial_settings.global().permissions),
        ));
        let (project_trust, _trust_rx) = ProjectTrustService::new(
            &config.agent_dir,
            config.trust_override,
            false,
            default_trust,
        )
        .map_err(|err| DaemonError::InvalidInput(err.to_string()))?;

        let mut owner_config = config.clone();
        owner_config.cwd = home_dir.clone();
        owner_config.workspace = None;
        owner_config.workspace_preset = None;
        owner_config.additional_dirs.clear();

        let owner_manager = build_manager(
            owner_config.clone(),
            project_trust.clone(),
            settings.clone(),
            false,
            None,
            None,
        );
        let guest_manager = build_manager(
            owner_config.clone(),
            project_trust.clone(),
            settings.clone(),
            true,
            None,
            None,
        );

        let pairing = PairingService::new(store.clone());
        let inbox = DurableInbox::new(store.clone(), pairing.clone());
        let outbox = DurableOutbox::new(store.clone(), pairing.clone());
        let approvals = ApprovalService::new(store.clone(), outbox.clone()).with_rule_persister(
            build_rule_persister(settings.clone(), Arc::clone(&initial_permission_config)),
        );
        let worktrees = ManagedWorktreeService::new(&config.agent_dir);

        let persisted_index = load_persisted_session_index(&sessions_dir);

        Ok(Self {
            base_config: config,
            owner_config,
            home_dir,
            sessions_dir,
            settings,
            project_trust,
            store,
            pairing,
            inbox,
            outbox,
            approvals,
            worktrees,
            owner_manager,
            guest_manager,
            idle_ttl: DEFAULT_DAEMON_SESSION_IDLE_TTL,
            timer_ticker: None,
            channel_driver: None,
            js_plugin_host: None,
            mcp_oauth_host: None,
            permission_config: initial_permission_config,
            extra_readonly_tools: BTreeSet::new(),
            base_allowlisted_build_commands: Vec::new(),
            extra_presets: Arc::new(BTreeMap::new()),
            cache: Mutex::new(HashMap::new()),
            session_id_to_thread: Mutex::new(persisted_index),
            adopted_locators: Mutex::new(HashMap::new()),
            live_event_sink: std::sync::RwLock::new(None),
        })
    }

    pub fn with_idle_ttl(mut self, idle_ttl: Duration) -> Self {
        self.idle_ttl = idle_ttl;
        self
    }

    pub fn with_timer_ticker(mut self, ticker: GlobalTimerTicker) -> Self {
        self.timer_ticker = Some(ticker);
        self
    }

    pub fn with_channel_driver(mut self, driver: Arc<ChannelPluginDriver>) -> Self {
        self.channel_driver = Some(driver);
        self
    }

    pub fn with_js_plugin_host(mut self, host: Arc<dyn JsPluginHost>) -> Self {
        self.js_plugin_host = Some(host);
        self.rebuild_managers();
        self
    }

    pub fn with_mcp_oauth_host(mut self, host: Arc<dyn pi_plugin_mcp::McpOAuthHost>) -> Self {
        self.mcp_oauth_host = Some(host);
        self.rebuild_managers();
        self
    }

    pub fn with_readonly_tools(
        mut self,
        tools: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        for tool in tools {
            let trimmed = tool.into().trim().to_owned();
            if !trimmed.is_empty() {
                self.extra_readonly_tools.insert(trimmed);
            }
        }
        self
    }

    pub fn with_permission_mode(self, mode: OwnerPermissionMode) -> Self {
        self.permission_config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mode = mode;
        self
    }

    pub fn with_shared_permission_config(
        mut self,
        config: Arc<std::sync::RwLock<PermissionConfig>>,
    ) -> Self {
        self.approvals = self.approvals.with_rule_persister(build_rule_persister(
            self.settings.clone(),
            Arc::clone(&config),
        ));
        self.permission_config = config;
        self
    }

    pub fn permission_config(&self) -> PermissionConfig {
        self.permission_config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn permission_mode(&self) -> OwnerPermissionMode {
        self.permission_config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mode
    }

    /// Returns a [`RulePersister`] that atomically appends remembered `permissions.allow` rules
    /// to global `settings.json` and hot-updates this runner's shared [`PermissionConfig`].
    pub fn rule_persister(&self) -> RulePersister {
        build_rule_persister(self.settings.clone(), Arc::clone(&self.permission_config))
    }

    pub fn with_allowlisted_build_commands(
        mut self,
        commands: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let extra: Vec<String> = commands.into_iter().map(Into::into).collect();
        self.base_allowlisted_build_commands =
            merge_allowlisted_commands(&self.base_allowlisted_build_commands, &extra);
        self
    }

    pub fn with_workspace_preset(mut self, preset: NamedWorkspacePreset) -> Self {
        let mut map = (*self.extra_presets).clone();
        map.insert(preset.name.clone(), preset);
        self.extra_presets = Arc::new(map);
        self
    }

    fn rebuild_managers(&mut self) {
        self.owner_manager = build_manager(
            self.owner_config.clone(),
            self.project_trust.clone(),
            self.settings.clone(),
            false,
            self.js_plugin_host.clone(),
            self.mcp_oauth_host.clone(),
        );
        self.guest_manager = build_manager(
            self.owner_config.clone(),
            self.project_trust.clone(),
            self.settings.clone(),
            true,
            self.js_plugin_host.clone(),
            self.mcp_oauth_host.clone(),
        );
    }

    pub fn home_dir(&self) -> &Path {
        &self.home_dir
    }

    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    pub fn store(&self) -> &DaemonStore {
        &self.store
    }

    pub fn pairing(&self) -> &PairingService {
        &self.pairing
    }

    pub fn inbox(&self) -> &DurableInbox {
        &self.inbox
    }

    pub fn outbox(&self) -> &DurableOutbox {
        &self.outbox
    }

    pub fn approvals(&self) -> &ApprovalService {
        &self.approvals
    }

    pub fn worktrees(&self) -> &ManagedWorktreeService {
        &self.worktrees
    }

    pub fn timer_source(&self) -> CodingTimerSource {
        let mut source =
            CodingTimerSource::new(&self.base_config.agent_dir, self.project_trust.clone())
                .with_configured_cwd(&self.base_config.cwd);
        for preset in self.extra_presets.values() {
            source = source.with_workspace_preset(preset.clone());
        }
        source
    }

    pub fn timer_ticker(&self) -> Option<&GlobalTimerTicker> {
        self.timer_ticker.as_ref()
    }

    /// Snapshots all currently cached in-memory daemon sessions.
    pub fn active_sessions(&self) -> Vec<ActiveDaemonSessionInfo> {
        let now = Instant::now();
        let mut list: Vec<ActiveDaemonSessionInfo> = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .map(|entry| {
                let current = entry.session.current();
                ActiveDaemonSessionInfo {
                    thread: entry.thread.clone(),
                    session_id: entry.session.id(),
                    session_file: entry
                        .session
                        .session_file()
                        .or_else(|| Some(entry.jsonl_path.clone())),
                    active_cwd: entry.state.active_cwd(),
                    active_workspace: entry.state.active_workspace_name(),
                    is_guest_oncall: entry.is_guest_oncall,
                    is_idle: current.is_idle(),
                    idle_for_ms: u64::try_from(
                        now.saturating_duration_since(entry.last_active_at)
                            .as_millis(),
                    )
                    .unwrap_or(u64::MAX),
                }
            })
            .collect();
        list.sort_by(|left, right| left.session_id.cmp(&right.session_id));
        list
    }

    /// Closes and evicts idle sessions from memory whose idle time has reached `self.idle_ttl`,
    /// preserving their Pi v4 JSONL session logs and workspace sidecars on disk for seamless resume.
    pub async fn evict_idle_sessions(&self) -> usize {
        let now = Instant::now();
        let to_evict: Vec<CachedDaemonSession> = {
            let mut guard = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let expired_keys: Vec<ThreadKey> = guard
                .iter()
                .filter(|(_, entry)| {
                    entry.session.current().is_idle()
                        && now.saturating_duration_since(entry.last_active_at) >= self.idle_ttl
                })
                .map(|(thread, _)| thread.clone())
                .collect();
            expired_keys
                .into_iter()
                .filter_map(|key| guard.remove(&key))
                .collect()
        };

        let mut evicted = 0;
        for entry in to_evict {
            let manager = if entry.is_guest_oncall {
                &self.guest_manager
            } else {
                &self.owner_manager
            };
            let _ = manager.close_session(&entry.session).await;
            evicted += 1;
        }
        evicted
    }

    /// Releases an in-memory session lease for `thread` (closing the live handle while keeping
    /// its persisted Pi v4 JSONL file on disk, e.g. for `pi attach`).
    pub async fn release_session_lease(&self, thread: &ThreadKey) -> bool {
        let removed = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(thread);
        let Some(entry) = removed else {
            return false;
        };
        let manager = if entry.is_guest_oncall {
            &self.guest_manager
        } else {
            &self.owner_manager
        };
        let _ = manager.close_session(&entry.session).await;
        true
    }

    /// Releases an in-memory session lease by `session_id`, returning its JSONL file path if known.
    pub async fn release_session_by_id(&self, session_id: &str) -> Option<PathBuf> {
        let thread = {
            let cache_guard = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache_guard
                .iter()
                .find_map(|(thread, entry)| {
                    (entry.session.id() == session_id).then(|| thread.clone())
                })
                .or_else(|| {
                    self.session_id_to_thread
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get(session_id)
                        .cloned()
                })
        }?;
        let path = self.jsonl_path_for_thread(&thread);
        let _ = self.release_session_lease(&thread).await;
        path.exists().then_some(path)
    }

    /// Binds `thread` to an existing Pi v4 JSONL session file on disk (`pi handoff` / `AdoptSession`),
    /// returning the adopted session ID.
    pub async fn adopt_session(
        &self,
        thread: &ThreadKey,
        session_locator: &Path,
    ) -> Result<String, DaemonError> {
        let canonical = fs::canonicalize(session_locator).map_err(|err| {
            DaemonError::InvalidInput(format!(
                "cannot adopt session {}: {err}",
                session_locator.display()
            ))
        })?;
        let doc = pi_session_jsonl::read_jsonl(&canonical).map_err(|err| {
            DaemonError::InvalidInput(format!(
                "invalid Pi v4 session {}: {err}",
                canonical.display()
            ))
        })?;
        let _ = self.release_session_lease(thread).await;
        self.adopted_locators
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(thread.clone(), canonical.clone());
        self.record_thread_binding(thread, &doc.header.id, &canonical, false);
        Ok(doc.header.id)
    }

    /// Gracefully closes all cached daemon sessions across Owner and Guest Oncall managers.
    pub async fn shutdown(&self) -> Result<(), DaemonError> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let owner_res = self.owner_manager.shutdown().await;
        let guest_res = self.guest_manager.shutdown().await;
        owner_res.map_err(|err| DaemonError::TransientStorage(err.to_string()))?;
        guest_res.map_err(|err| DaemonError::TransientStorage(err.to_string()))?;
        Ok(())
    }

    /// Claims the next ready [`InboxClaim`] (if any) and executes it immediately.
    pub async fn execute_next_ready(
        &self,
        now_ms: i64,
        max_active: usize,
    ) -> Result<Option<DaemonClaimOutcome>, DaemonError> {
        let Some(claim) = self.inbox.claim_next_ready(now_ms, max_active)? else {
            return Ok(None);
        };
        self.execute_claim(claim).await.map(Some)
    }

    /// Executes a claimed [`InboxClaim`] against the thread's cached or resumed [`PiSession`],
    /// finalizing Outbox delivery/silence, completing the Inbox lease, and settling any timer leases.
    pub async fn execute_claim(
        &self,
        claim: InboxClaim,
    ) -> Result<DaemonClaimOutcome, DaemonError> {
        let _ = self.evict_idle_sessions().await;
        let result = self.execute_claim_inner(&claim).await;
        if let Err(ref error) = result
            && let Some(ref ticker) = self.timer_ticker
        {
            let now_ms = pi_utils::time::unix_timestamp_ms();
            let _ = ticker.settle_claim(
                &claim,
                TimerRunOutcome::failed(now_ms, None, error.to_string()),
            );
        }
        result
    }

    async fn execute_claim_inner(
        &self,
        claim: &InboxClaim,
    ) -> Result<DaemonClaimOutcome, DaemonError> {
        let now_ms = resolve_claim_now_ms(claim.claimed_at_ms);
        let chain_depth = match &self.timer_ticker {
            Some(ticker) => ticker.observe_claim_chain_depth(claim),
            None => effective_chain_depth_for_claim(claim),
        };

        // Handle pure out-of-band `Control` actions (`Interrupt` / `AdoptSession`) before booting an LLM turn.
        if claim.envelopes.len() == 1
            && let InboundKind::Control { ref action } = claim.envelopes[0].kind
        {
            match action {
                ControlAction::Interrupt => {
                    let maybe_cached = self
                        .cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get(&claim.thread)
                        .cloned();
                    let (session_id, session_file, active_cwd, active_workspace) =
                        if let Some(entry) = maybe_cached {
                            entry.session.abort();
                            (
                                entry.session.id(),
                                entry.session.session_file(),
                                entry.state.active_cwd(),
                                entry.state.active_workspace_name(),
                            )
                        } else {
                            (String::new(), None, self.home_dir.clone(), None)
                        };
                    self.inbox.complete_claim(&claim.claim_id, now_ms)?;
                    return Ok(DaemonClaimOutcome {
                        claim_id: claim.claim_id.clone(),
                        thread: claim.thread.clone(),
                        session_id,
                        session_file,
                        active_cwd,
                        active_workspace,
                        assistant_text: None,
                        finalize_outcome: FinalizeRunOutcome::SilentRun,
                        diagnostics: Vec::new(),
                        deferred_for_approval: false,
                    });
                }
                ControlAction::AdoptSession { session_id } => {
                    let target_path = self.resolve_adoptable_session_path(session_id)?;
                    let adopted_id = self.adopt_session(&claim.thread, &target_path).await?;
                    self.inbox.complete_claim(&claim.claim_id, now_ms)?;
                    return Ok(DaemonClaimOutcome {
                        claim_id: claim.claim_id.clone(),
                        thread: claim.thread.clone(),
                        session_id: adopted_id,
                        session_file: Some(target_path),
                        active_cwd: self.home_dir.clone(),
                        active_workspace: None,
                        assistant_text: None,
                        finalize_outcome: FinalizeRunOutcome::SilentRun,
                        diagnostics: Vec::new(),
                        deferred_for_approval: false,
                    });
                }
                ControlAction::Steer { .. } => {}
            }
        }

        // Resolve any `ApprovalDecision` envelopes, minting `ApprovalGrant`s and locating the
        // exact target session thread (supporting both same-thread and cross-thread Owner DM approvals).
        let mut target_thread = claim.thread.clone();
        let mut target_access_profile = claim.access_profile.clone();
        let is_guest_oncall_claim = claim.access_profile.is_guest_oncall();
        let claim_reply_to_message_id = claim.envelopes.iter().rev().find_map(|env| {
            env.external_message_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        });
        let attachments_staging_root = self
            .base_config
            .agent_dir
            .join("daemon")
            .join("attachments");
        let mut run_ctx = RunOutboxContext::from_claim(claim).with_now_ms(now_ms);
        let mut prompt_sections = Vec::new();
        let mut inbound_images: Vec<ImageContent> = Vec::new();

        for envelope in &claim.envelopes {
            match &envelope.kind {
                InboundKind::ApprovalDecision {
                    approval_id,
                    decision,
                    actor_id,
                } => {
                    let resolution = self.approvals.resolve_or_load_for_claim(
                        approval_id,
                        decision.clone(),
                        actor_id,
                        &claim.event_id,
                        claim.recovered_from_crash,
                        now_ms,
                    )?;
                    if let Some(bound_thread) = self
                        .lookup_thread_for_session_id(&resolution.approval.session_id)
                        .or_else(|| resolution.approval.thread.clone())
                    {
                        target_thread = bound_thread.clone();
                        target_access_profile = AccessProfile::owner();
                        if bound_thread.channel_id == TIMER_CHANNEL_ID {
                            run_ctx = RunOutboxContext::silent_unless_actionable()
                                .with_source_thread(bound_thread)
                                .with_now_ms(now_ms);
                        } else {
                            run_ctx =
                                RunOutboxContext::conversational(bound_thread).with_now_ms(now_ms);
                        }
                    } else if claim.thread.channel_id != TIMER_CHANNEL_ID {
                        run_ctx = RunOutboxContext::conversational(claim.thread.clone())
                            .with_now_ms(now_ms);
                    }
                    if let Some(ref ws) = resolution.approval.workspace {
                        run_ctx = run_ctx.with_workspace(ws.clone());
                    }
                    prompt_sections.push(resume_prompt_for_approval_resolution(&resolution));
                }
                _ => {
                    let (rendered, mut images) = render_inbound_envelope(
                        envelope,
                        is_guest_oncall_claim,
                        &attachments_staging_root,
                    )
                    .await;
                    prompt_sections.push(rendered);
                    inbound_images.append(&mut images);
                }
            }
        }

        if run_ctx.reply_to_message_id().is_none()
            && target_thread == claim.thread
            && let Some(ref msg_id) = claim_reply_to_message_id
        {
            run_ctx = run_ctx.with_reply_to_message_id(msg_id.clone());
        }
        if target_access_profile.is_guest_oncall() {
            run_ctx = run_ctx.with_allowed_attachment_roots(Vec::new());
        } else {
            run_ctx = run_ctx
                .with_allowed_attachment_roots(vec![
                    self.home_dir.clone(),
                    self.base_config
                        .agent_dir
                        .join("daemon")
                        .join("attachments"),
                    std::env::temp_dir(),
                ])
                .with_agent_dir(self.base_config.agent_dir.clone());
        }

        if claim.envelopes.len() > 1
            && claim
                .envelopes
                .iter()
                .all(|env| matches!(env.kind, InboundKind::Alert { .. }))
        {
            prompt_sections = vec![render_coalesced_alerts(&claim.envelopes)];
        }

        let prompt_text = prompt_sections.join("\n\n");
        let use_subagent_origin = is_background_timer_or_alert_claim(claim);

        let mut cached = self
            .acquire_session_for_thread(
                &target_thread,
                &target_access_profile,
                &run_ctx,
                chain_depth,
                use_subagent_origin,
            )
            .await?;

        if cached.is_guest_oncall || target_access_profile.is_guest_oncall() {
            run_ctx = run_ctx.with_allowed_attachment_roots(Vec::new());
        } else {
            run_ctx = run_ctx
                .with_allowed_attachment_roots(cached.state.allowed_attachment_roots())
                .with_agent_dir(self.base_config.agent_dir.clone());
        }

        cached.state.set_background_wake(use_subagent_origin);
        cached
            .state
            .set_run_context(Some(run_ctx.clone()), chain_depth);
        if cached.last_target != *run_ctx.target() {
            cached
                .session
                .reload()
                .await
                .map_err(|err| DaemonError::TransientStorage(err.to_string()))?;
            cached.last_target = run_ctx.target().clone();
            self.update_cached_target(&target_thread, run_ctx.target().clone());
        }

        let session_id = cached.session.id();
        cached.state.set_session_id_hint(session_id.clone());

        let approvals_before = self.approvals.list_approvals(Some(&session_id))?.len();
        let active_live_sink = self
            .live_event_sink
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        let run_reply_to_message_id = run_ctx.reply_to_message_id().map(str::to_owned);
        let observer_guard = active_live_sink.as_ref().map(|sink| {
            sink(pi_daemon::DaemonLiveEvent::RunStarted {
                session_id: session_id.clone(),
                claim_id: Some(claim.claim_id.clone()),
                thread: Some(target_thread.clone()),
                reply_to_message_id: run_reply_to_message_id.clone(),
            });
            host_impl::spawn_live_event_forwarder(
                cached.session.observe(),
                session_id.clone(),
                Arc::clone(sink),
            )
        });

        let session_input = if inbound_images.is_empty() {
            SessionInput::new(prompt_text)
        } else {
            SessionInput::new(prompt_text).with_images(inbound_images)
        };
        let prompt_result = cached.session.current().prompt(session_input).await;
        if let Some(guard) = observer_guard {
            guard.finish().await;
        }

        let prompt_outcome = match prompt_result {
            Ok(outcome) => outcome,
            Err(err) => {
                let err_msg = format!("session run failed: {err}");
                if let Some(ref sink) = active_live_sink {
                    sink(pi_daemon::DaemonLiveEvent::RunFinished {
                        session_id: session_id.clone(),
                        claim_id: Some(claim.claim_id.clone()),
                        deferred_for_approval: false,
                        error: Some(err_msg.clone()),
                    });
                }
                return Err(DaemonError::TransientStorage(err_msg));
            }
        };

        let all_approvals_after = match self.approvals.list_approvals(Some(&session_id)) {
            Ok(approvals) => approvals,
            Err(err) => {
                if let Some(ref sink) = active_live_sink {
                    sink(pi_daemon::DaemonLiveEvent::RunFinished {
                        session_id: session_id.clone(),
                        claim_id: Some(claim.claim_id.clone()),
                        deferred_for_approval: false,
                        error: Some(err.to_string()),
                    });
                }
                return Err(err);
            }
        };
        let deferred_for_approval = all_approvals_after.len() > approvals_before;
        let finish_error = if deferred_for_approval {
            None
        } else {
            extract_run_finish_error(&prompt_outcome)
        };
        if let Some(ref sink) = active_live_sink {
            for approval in all_approvals_after.iter().skip(approvals_before) {
                sink(pi_daemon::DaemonLiveEvent::ApprovalRequested {
                    session_id: session_id.clone(),
                    approval: Box::new(approval.clone()),
                });
            }
            sink(pi_daemon::DaemonLiveEvent::RunFinished {
                session_id: session_id.clone(),
                claim_id: Some(claim.claim_id.clone()),
                deferred_for_approval,
                error: finish_error,
            });
        }
        if deferred_for_approval {
            // Ensure `finalize_run_output` sees the `ApprovalRequest` Outbox card even when
            // `ApprovalGatePlugin` used an earlier generation's `default_run_context`.
            if run_ctx.explicit_send_count() == 0 {
                run_ctx.record_explicit_send();
            }
            if let Some(newest_pending) = all_approvals_after.last() {
                let active_ws = cached
                    .state
                    .active_workspace_name()
                    .or_else(|| run_ctx.workspace().map(str::to_owned));
                let checkpoint = match active_ws {
                    Some(ws) => TaskCheckpoint::for_workspace(
                        ws,
                        newest_pending.summary.clone(),
                        Some(format!("owner approval {}", newest_pending.approval_id)),
                        now_ms,
                    ),
                    None => TaskCheckpoint::global(
                        newest_pending.summary.clone(),
                        Some(format!("owner approval {}", newest_pending.approval_id)),
                        now_ms,
                    ),
                };
                let _ = self.outbox.save_task_checkpoint(&checkpoint);
            }
        }

        let assistant_text = extract_assistant_text(&prompt_outcome, deferred_for_approval);
        let finalize_now_ms = advance_claim_now_ms(now_ms);
        let effective_finalize_ctx = cached
            .state
            .effective_run_context()
            .unwrap_or_else(|| run_ctx.clone());
        let finalize_outcome = self.outbox.finalize_run_output(
            &effective_finalize_ctx,
            assistant_text.as_deref(),
            finalize_now_ms,
        )?;

        cached.state.set_run_context(None, chain_depth);
        self.touch_cached_session(
            &target_thread,
            &session_id,
            &cached.jsonl_path,
            cached.is_guest_oncall,
        );

        let diagnostics = if !cached.diagnostics_reported.swap(true, Ordering::AcqRel) {
            cached
                .session
                .current()
                .runtime_inventory()
                .diagnostics()
                .iter()
                .map(|diag| diag.message.clone())
                .collect()
        } else {
            Vec::new()
        };

        self.inbox
            .complete_claim(&claim.claim_id, finalize_now_ms)?;
        if let Some(ref ticker) = self.timer_ticker {
            ticker.settle_claim(
                claim,
                TimerRunOutcome::completed(
                    finalize_now_ms,
                    Some(session_id.clone()),
                    assistant_text.clone().unwrap_or_default(),
                ),
            )?;
        }

        Ok(DaemonClaimOutcome {
            claim_id: claim.claim_id.clone(),
            thread: target_thread,
            session_id,
            session_file: cached.session.session_file().or(Some(cached.jsonl_path)),
            active_cwd: cached.state.active_cwd(),
            active_workspace: cached.state.active_workspace_name(),
            assistant_text,
            finalize_outcome,
            diagnostics,
            deferred_for_approval,
        })
    }

    async fn acquire_session_for_thread(
        &self,
        thread: &ThreadKey,
        access_profile: &AccessProfile,
        run_ctx: &RunOutboxContext,
        chain_depth: u32,
        use_subagent_origin: bool,
    ) -> Result<CachedDaemonSession, DaemonError> {
        let stale_origin_entry = {
            let mut guard = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = guard.get_mut(thread) {
                if existing.use_subagent_origin == use_subagent_origin {
                    existing.last_active_at = Instant::now();
                    return Ok(existing.clone());
                }
                guard.remove(thread)
            } else {
                None
            }
        };
        let inherited_diagnostics_reported = stale_origin_entry
            .as_ref()
            .map(|entry| Arc::clone(&entry.diagnostics_reported));
        if let Some(evicted) = stale_origin_entry {
            let manager = if evicted.is_guest_oncall {
                &self.guest_manager
            } else {
                &self.owner_manager
            };
            let _ = manager.close_session(&evicted.session).await;
        }

        let is_guest_oncall = access_profile.is_guest_oncall();
        let jsonl_path = self.jsonl_path_for_thread(thread);
        let state_sidecar_path =
            (!is_guest_oncall).then(|| self.workspace_sidecar_path_for_thread(thread));

        let (initial_ws_state, initial_profile, guest_preset_spec) = match access_profile {
            AccessProfile::GuestOncall { workspace } => {
                let preset = self.resolve_workspace_preset(workspace)?;
                let spec = resolve_preset_spec(&preset, &self.base_config.agent_dir)
                    .map_err(|err| DaemonError::InvalidInput(err.to_string()))?;
                let (instr, _) = resolve_preset_instructions(&preset, &self.base_config.agent_dir);
                let ws_state = DaemonWorkspaceState {
                    workspace_name: Some(preset.name.clone()),
                    mode: Some(WorkspaceEnterMode::ReadOnly),
                    snapshot: spec.clone().snapshot(),
                    confine_to_roots: true,
                    worktree: None,
                    workspace_instructions: instr,
                    context_files: Vec::new(),
                };
                (
                    ws_state,
                    AccessProfile::guest_oncall(preset.name.clone()),
                    Some((preset.name, spec)),
                )
            }
            AccessProfile::Owner {
                in_isolated_worktree,
                allowlisted_build_commands,
                ..
            } => {
                let merged_allowlist = merge_allowlisted_commands(
                    &self.base_allowlisted_build_commands,
                    allowlisted_build_commands,
                );
                let ws_state = DaemonWorkspaceState {
                    workspace_name: None,
                    mode: None,
                    snapshot: WorkspaceSpec::from_cwd(&self.home_dir).snapshot(),
                    confine_to_roots: false,
                    worktree: None,
                    workspace_instructions: None,
                    context_files: Vec::new(),
                };
                (
                    ws_state,
                    AccessProfile::Owner {
                        in_isolated_worktree: *in_isolated_worktree,
                        allowlisted_build_commands: merged_allowlist,
                        is_background_wake: use_subagent_origin,
                    },
                    None,
                )
            }
        };

        let initial_project_trusted = if is_guest_oncall {
            evaluate_repo_resource_trust(&self.project_trust, initial_ws_state.snapshot.cwd())
        } else {
            false
        };

        let state = Arc::new(DaemonSessionState::new(
            self.base_config.agent_dir.clone(),
            self.project_trust.clone(),
            initial_project_trusted,
            initial_ws_state,
            initial_profile,
            self.base_allowlisted_build_commands.clone(),
            state_sidecar_path.clone(),
        ));
        if let Some(ref sidecar) = state_sidecar_path
            && let Some(persisted) =
                read_persisted_workspace_state(sidecar).map_err(DaemonError::FatalStorage)?
        {
            state.apply_persisted(&persisted);
        }
        state.set_run_context(Some(run_ctx.clone()), chain_depth);

        let overlay =
            self.build_generation_overlay(thread.clone(), Arc::clone(&state), use_subagent_origin);

        let manager = if is_guest_oncall {
            &self.guest_manager
        } else {
            &self.owner_manager
        };

        let session = if jsonl_path.exists() {
            manager
                .open_session(
                    &jsonl_path,
                    OpenSessionOptions {
                        generation_overlay: overlay,
                    },
                )
                .await
                .map_err(|err| DaemonError::TransientStorage(err.to_string()))?
        } else {
            let mut create_opts = jsonl_session_options(&jsonl_path).overlay(overlay);
            if let Some((preset_name, guest_spec)) = guest_preset_spec {
                create_opts = create_opts
                    .with_workspace(&guest_spec)
                    .map_err(|err| DaemonError::InvalidInput(err.to_string()))?
                    .metadata(workspace_preset_metadata(&preset_name, true));
            } else {
                create_opts = create_opts
                    .with_cwd(&self.home_dir)
                    .map_err(|err| DaemonError::InvalidInput(err.to_string()))?;
            }
            manager
                .create_session(create_opts)
                .await
                .map_err(|err| DaemonError::TransientStorage(err.to_string()))?
        };

        let session_id = session.id();
        state.set_session_id_hint(session_id.clone());
        self.record_thread_binding(thread, &session_id, &jsonl_path, is_guest_oncall);

        let entry = CachedDaemonSession {
            thread: thread.clone(),
            session,
            state,
            jsonl_path,
            is_guest_oncall,
            use_subagent_origin,
            last_target: run_ctx.target().clone(),
            last_active_at: Instant::now(),
            diagnostics_reported: inherited_diagnostics_reported
                .unwrap_or_else(|| Arc::new(AtomicBool::new(false))),
        };
        let mut guard = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .entry(thread.clone())
            .or_insert_with(|| entry.clone())
            .clone())
    }

    fn build_generation_overlay(
        &self,
        bound_thread: ThreadKey,
        state: Arc<DaemonSessionState>,
        use_subagent_origin: bool,
    ) -> SessionGenerationOverlay {
        let settings_snapshot = self.settings.load(
            &self
                .owner_config
                .settings_context(state.is_project_trusted()),
        );
        let effective_settings = settings_snapshot.effective();
        let effective_features = self.owner_config.effective_features(effective_settings);
        let auto_resize_images = effective_settings.images.auto_resize;
        let has_hashline = !state.is_guest_oncall && effective_features.hashline;
        let has_schedule = !state.is_guest_oncall && effective_features.schedule;
        let bash_options = BashToolOptions::new(
            effective_settings
                .shell_path
                .as_deref()
                .map(expand_tilde_path),
            effective_settings.shell_command_prefix.clone(),
        );

        let outbox = self.outbox.clone();
        let worktrees = self.worktrees.clone();
        let channel_driver = self.channel_driver.clone();
        let extra_presets = Arc::clone(&self.extra_presets);
        let state_for_daemon_plugin = Arc::clone(&state);

        let approvals = self.approvals.clone();
        let shared_permission_config = Arc::clone(&self.permission_config);
        let scoped_overlay_perms = if self.owner_config.workspace_preset.is_some() {
            &settings_snapshot.workspace().permissions
        } else {
            &settings_snapshot.project().permissions
        };
        let scoped_rules = PermissionRuleSet {
            deny: scoped_overlay_perms.deny.clone(),
            ask: scoped_overlay_perms.ask.clone(),
            allow: scoped_overlay_perms.allow.clone(),
        };
        let policy = UnattendedPolicy::new()
            .with_permission_config(self.permission_config())
            .with_rules(scoped_rules)
            .with_readonly_tools(self.extra_readonly_tools.iter().cloned());
        let state_for_approval_gate = Arc::clone(&state);

        let mut overlay = SessionGenerationOverlay::new();
        if use_subagent_origin {
            overlay = overlay.with_execution_origin(SessionExecutionOrigin::Subagent);
        }

        overlay
            .with_plugin(move || {
                Arc::new(DaemonSessionPlugin {
                    state: Arc::clone(&state_for_daemon_plugin),
                    outbox: outbox.clone(),
                    worktrees: worktrees.clone(),
                    channel_driver: channel_driver.clone(),
                    bound_thread: bound_thread.clone(),
                    extra_presets: Arc::clone(&extra_presets),
                    auto_resize_images,
                    has_hashline,
                    has_schedule,
                    bash_options: bash_options.clone(),
                })
            })
            .with_plugin(move || {
                let clock_state = Arc::clone(&state_for_approval_gate);
                let mut gate = ApprovalGatePlugin::new(approvals.clone())
                    .with_policy(policy.clone())
                    .with_shared_permission_config(Arc::clone(&shared_permission_config))
                    .with_shared_access_profile(Arc::clone(&state_for_approval_gate.access_profile))
                    .with_clock(move || clock_state.effective_now_ms());
                if let Some(sid) = state_for_approval_gate.session_id_hint() {
                    gate = gate.with_session_id(sid);
                }
                Arc::new(DaemonLiveApprovalGatePlugin {
                    inner: gate,
                    state: Arc::clone(&state_for_approval_gate),
                })
            })
    }

    fn resolve_workspace_preset(
        &self,
        requested: &str,
    ) -> Result<NamedWorkspacePreset, DaemonError> {
        let name = requested.trim();
        if let Some(preset) = self.extra_presets.get(name) {
            return Ok(preset.clone());
        }
        if name == "default"
            && let Some(preset) = self.extra_presets.values().find(|entry| entry.default)
        {
            return Ok(preset.clone());
        }
        let path = self.base_config.agent_dir.join(WORKSPACES_FILE_NAME);
        let doc = WorkspacesDocument::load_file(&path)
            .map_err(|err| DaemonError::InvalidInput(err.to_string()))?
            .ok_or_else(|| {
                DaemonError::InvalidInput(format!(
                    "workspace {name:?} requested, but {} does not exist",
                    path.display()
                ))
            })?;
        doc.resolve(name)
            .cloned()
            .map_err(|err| DaemonError::InvalidInput(err.to_string()))
    }

    fn resolve_adoptable_session_path(
        &self,
        session_id_or_path: &str,
    ) -> Result<PathBuf, DaemonError> {
        let candidate = Path::new(session_id_or_path.trim());
        if candidate.is_file() {
            return Ok(candidate.to_path_buf());
        }
        let target_id = session_id_or_path.trim();
        for root in [
            self.sessions_dir.clone(),
            self.base_config.agent_dir.join("sessions"),
        ] {
            if !root.is_dir() {
                continue;
            }
            let repo = JsonlSessionRepo::new(&root);
            if let Ok(summaries) = SessionRepository::list(&repo)
                && let Some(path) = summaries
                    .into_iter()
                    .find(|summary| summary.id == target_id)
                    .and_then(|summary| summary.session_file)
            {
                return Ok(path);
            }
        }
        Err(DaemonError::InvalidInput(format!(
            "unknown session to adopt: {session_id_or_path:?}"
        )))
    }

    fn thread_file_stem(&self, thread: &ThreadKey) -> String {
        let canonical = serde_json::to_string(&(
            &thread.channel_id,
            &thread.conversation_id,
            &thread.thread_id,
        ))
        .unwrap_or_else(|_| thread.to_string());
        let hash = short_hex_hash(&canonical);
        let slug: String = format!("{}-{}", thread.channel_id, thread.conversation_id)
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                    ch
                } else {
                    '-'
                }
            })
            .take(36)
            .collect();
        let slug = slug.trim_matches('-');
        let slug = if slug.is_empty() { "thread" } else { slug };
        format!("{slug}-{hash}")
    }

    fn jsonl_path_for_thread(&self, thread: &ThreadKey) -> PathBuf {
        if let Some(adopted) = self
            .adopted_locators
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(thread)
            .cloned()
        {
            return adopted;
        }
        let binding_path = self.thread_binding_path_for_thread(thread);
        if let Ok(raw) = fs::read_to_string(&binding_path)
            && let Ok(binding) = serde_json::from_str::<PersistedThreadBinding>(&raw)
        {
            return binding.jsonl_path;
        }
        self.sessions_dir
            .join(format!("{}.jsonl", self.thread_file_stem(thread)))
    }

    fn workspace_sidecar_path_for_thread(&self, thread: &ThreadKey) -> PathBuf {
        self.sessions_dir
            .join(format!("{}.workspace.json", self.thread_file_stem(thread)))
    }

    fn thread_binding_path_for_thread(&self, thread: &ThreadKey) -> PathBuf {
        self.sessions_dir
            .join(format!("{}.thread.json", self.thread_file_stem(thread)))
    }

    fn record_thread_binding(
        &self,
        thread: &ThreadKey,
        session_id: &str,
        jsonl_path: &Path,
        is_guest_oncall: bool,
    ) {
        if !session_id.trim().is_empty() {
            self.session_id_to_thread
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(session_id.to_owned(), thread.clone());
        }
        let binding = PersistedThreadBinding {
            thread: thread.clone(),
            session_id: session_id.to_owned(),
            jsonl_path: jsonl_path.to_path_buf(),
            is_guest_oncall,
        };
        let path = self.thread_binding_path_for_thread(thread);
        if let Ok(bytes) = serde_json::to_vec_pretty(&binding)
            && let Ok(mut temp) = tempfile::NamedTempFile::new_in(&self.sessions_dir)
            && temp.write_all(&bytes).is_ok()
            && temp.flush().is_ok()
        {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = temp
                    .as_file()
                    .set_permissions(fs::Permissions::from_mode(0o600));
            }
            let _ = temp.persist(path);
        }
    }

    fn lookup_thread_for_session_id(&self, session_id: &str) -> Option<ThreadKey> {
        let trimmed = session_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(found) = self
            .session_id_to_thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(trimmed)
            .cloned()
        {
            return Some(found);
        }
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find_map(|(thread, entry)| (entry.session.id() == trimmed).then(|| thread.clone()))
    }

    fn update_cached_target(&self, thread: &ThreadKey, target: OutboxTarget) {
        if let Some(entry) = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(thread)
        {
            entry.last_target = target;
            entry.last_active_at = Instant::now();
        }
    }

    fn touch_cached_session(
        &self,
        thread: &ThreadKey,
        session_id: &str,
        jsonl_path: &Path,
        is_guest_oncall: bool,
    ) {
        if let Some(entry) = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(thread)
        {
            entry.last_active_at = Instant::now();
        }
        self.record_thread_binding(thread, session_id, jsonl_path, is_guest_oncall);
    }
}

fn build_manager(
    config: Config,
    project_trust: ProjectTrustService,
    settings: SettingsManager,
    guest_oncall_sandbox: bool,
    js_plugin_host: Option<Arc<dyn JsPluginHost>>,
    mcp_oauth_host: Option<Arc<dyn pi_plugin_mcp::McpOAuthHost>>,
) -> MultiSessionManager {
    let mut factory = ProductSessionFactory::new(config, project_trust, settings)
        .with_daemon_native_only(true)
        .with_daemon_guest_oncall_sandbox(guest_oncall_sandbox)
        .with_plugin_context(PresentationMode::Print, PluginContextBinding::new());
    if let Some(host) = js_plugin_host {
        factory = factory.with_js_plugin_host(host);
    }
    if !guest_oncall_sandbox && let Some(oauth) = mcp_oauth_host {
        factory = factory.with_mcp_oauth_host(oauth);
    }
    MultiSessionManager::new(factory)
}

fn load_persisted_session_index(sessions_dir: &Path) -> HashMap<String, ThreadKey> {
    let mut index = HashMap::new();
    let Ok(entries) = fs::read_dir(sessions_dir) else {
        return index;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.ends_with(".thread.json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(entry.path())
            && let Ok(binding) = serde_json::from_str::<PersistedThreadBinding>(&raw)
            && !binding.session_id.trim().is_empty()
        {
            index.insert(binding.session_id, binding.thread);
        }
    }
    index
}

fn is_background_timer_or_alert_claim(claim: &InboxClaim) -> bool {
    !claim.envelopes.is_empty()
        && claim.envelopes.iter().all(|env| {
            matches!(
                env.kind,
                InboundKind::TimerWake { .. } | InboundKind::Alert { .. }
            )
        })
}

const MAX_INBOUND_IMAGE_READ_BYTES: u64 = 20 * 1024 * 1024;

async fn render_inbound_envelope(
    envelope: &InboundEnvelope,
    is_guest_oncall: bool,
    attachments_staging_root: &Path,
) -> (String, Vec<ImageContent>) {
    match &envelope.kind {
        InboundKind::Prompt {
            text,
            attachments,
            workspace_hint,
            ..
        } => {
            let mut out = text.clone();
            let images = process_prompt_attachments(
                &mut out,
                attachments,
                is_guest_oncall,
                attachments_staging_root,
            )
            .await;
            if let Some(ws) = workspace_hint
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.push_str(&format!("\n\n[Workspace hint: `{ws}`]"));
            }
            (out, images)
        }
        InboundKind::Alert {
            title,
            body,
            workspace_hint,
            ..
        } => {
            let mut out = format!("Alert: {title}\n\n{body}");
            if let Some(ws) = workspace_hint
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.push_str(&format!("\n\n[Workspace hint: `{ws}`]"));
            }
            (out, Vec::new())
        }
        InboundKind::TimerWake {
            job_id,
            job_name,
            prompt,
            workspace_hint,
            ..
        } => {
            let mut out = format!("Scheduled task `{job_name}` ({job_id}):\n\n{prompt}");
            if let Some(ws) = workspace_hint
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.push_str(&format!("\n\n[Workspace hint: `{ws}`]"));
            }
            (out, Vec::new())
        }
        InboundKind::ApprovalDecision {
            approval_id,
            decision,
            actor_id,
        } => (
            format!("Approval decision on {approval_id} by {actor_id}: {decision:?}"),
            Vec::new(),
        ),
        InboundKind::Control { action } => (
            match action {
                ControlAction::Steer { text } => text.clone(),
                ControlAction::Interrupt => "[Control: Interrupt]".to_owned(),
                ControlAction::AdoptSession { session_id } => {
                    format!("[Control: AdoptSession {session_id}]")
                }
            },
            Vec::new(),
        ),
    }
}

fn render_coalesced_alerts(envelopes: &[InboundEnvelope]) -> String {
    let mut lines = vec![format!(
        "Coalesced Alert Batch ({} events):",
        envelopes.len()
    )];
    for (idx, env) in envelopes.iter().enumerate() {
        if let InboundKind::Alert {
            title,
            body,
            workspace_hint,
            ..
        } = &env.kind
        {
            let ws_tag = workspace_hint
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|ws| format!(" [workspace: `{ws}`]"))
                .unwrap_or_default();
            lines.push(format!("{}. **{}**{}: {}", idx + 1, title, ws_tag, body));
        }
    }
    lines.join("\n")
}

fn resolve_local_attachment_path(uri_or_data: &str) -> Option<PathBuf> {
    let trimmed = uri_or_data.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("data:")
    {
        return None;
    }
    let raw = trimmed.strip_prefix("file://").unwrap_or(trimmed);
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    Some(PathBuf::from(raw))
}

async fn process_prompt_attachments(
    out: &mut String,
    attachments: &[InboundAttachment],
    is_guest_oncall: bool,
    attachments_staging_root: &Path,
) -> Vec<ImageContent> {
    if attachments.is_empty() {
        return Vec::new();
    }
    let attachments_owned = attachments.to_vec();
    let staging_root = attachments_staging_root.to_path_buf();
    let (images, image_notes, file_hints) = tokio::task::spawn_blocking(move || {
        process_prompt_attachments_blocking(&attachments_owned, is_guest_oncall, &staging_root)
    })
    .await
    .unwrap_or_else(|_| (Vec::new(), Vec::new(), Vec::new()));

    for note in image_notes {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&note);
    }

    if !is_guest_oncall && !file_hints.is_empty() {
        out.push_str("\n\nAttachments:");
        for line in file_hints {
            out.push('\n');
            out.push_str(&line);
        }
    }

    images
}

fn process_prompt_attachments_blocking(
    attachments: &[InboundAttachment],
    is_guest_oncall: bool,
    attachments_staging_root: &Path,
) -> (Vec<ImageContent>, Vec<String>, Vec<String>) {
    let mut images = Vec::new();
    let mut image_notes = Vec::new();
    let mut file_hints = Vec::new();
    let policy = ImagePolicy::default();
    let canonical_staging_root = if is_guest_oncall {
        fs::canonicalize(attachments_staging_root).ok()
    } else {
        None
    };

    for att in attachments {
        let declared_image = att
            .mime_type
            .as_deref()
            .is_some_and(|mime| mime.trim().to_ascii_lowercase().starts_with("image/"));

        if let Some(local_path) = resolve_local_attachment_path(&att.uri_or_data) {
            // For `GuestOncall`, fail closed unless the canonicalized path resides strictly inside
            // canonicalized `<agent_dir>/daemon/attachments/` so a crafted payload or symlink can
            // never read arbitrary host image files.
            let allowed_read_path = if is_guest_oncall {
                match (
                    canonical_staging_root.as_ref(),
                    fs::canonicalize(&local_path).ok(),
                ) {
                    (Some(staging_root), Some(canonical))
                        if canonical.starts_with(staging_root) =>
                    {
                        Some(canonical)
                    }
                    _ => None,
                }
            } else {
                Some(local_path)
            };

            let maybe_image_bytes = if let Some(ref read_path) = allowed_read_path {
                let meta = fs::metadata(read_path).ok();
                let is_readable_regular_file = meta.as_ref().is_some_and(|m| {
                    m.is_file() && m.len() > 0 && m.len() <= MAX_INBOUND_IMAGE_READ_BYTES
                });
                if is_readable_regular_file {
                    if declared_image {
                        fs::read(read_path).ok()
                    } else if att.mime_type.is_none() {
                        fs::read(read_path)
                            .ok()
                            .filter(|bytes| detect_mime_type(bytes).is_some())
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            if let Some(bytes) = maybe_image_bytes {
                match process_image(&bytes, &policy) {
                    Ok(processed) => {
                        images.push(processed.content);
                        if !processed.hints.is_empty() {
                            image_notes.push(processed.hints.join("\n"));
                        }
                    }
                    Err(err) => {
                        if is_guest_oncall {
                            image_notes.push(format!(
                                "[Image attachment `{}` could not be loaded]",
                                att.name
                            ));
                        } else {
                            image_notes.push(format!(
                                "[Image attachment `{}` could not be processed: {err}]",
                                att.name
                            ));
                        }
                    }
                }
                continue;
            }

            if declared_image {
                if is_guest_oncall {
                    image_notes.push(format!(
                        "[Image attachment `{}` could not be loaded]",
                        att.name
                    ));
                } else {
                    image_notes.push(format!(
                        "[Image attachment `{}` could not be read from local file]",
                        att.name
                    ));
                }
                continue;
            }
        }

        // Non-image attachments: expose read-only local path hints ONLY for Owner.
        // GuestOncall strictly strips/ignores non-image local file paths.
        if !is_guest_oncall {
            let mime = att
                .mime_type
                .as_deref()
                .map(|m| format!(" ({m})"))
                .unwrap_or_default();
            file_hints.push(format!("- {}{}: {}", att.name, mime, att.uri_or_data));
        }
    }

    (images, image_notes, file_hints)
}

fn extract_run_finish_error(outcome: &PromptOutcome) -> Option<String> {
    let PromptOutcome::Agent(agent_outcome) = outcome else {
        return None;
    };
    let assistant = agent_outcome
        .new_messages
        .iter()
        .rev()
        .find_map(|msg| match msg {
            Message::Assistant(assistant) => Some(assistant),
            _ => None,
        })?;
    match assistant.stop_reason {
        StopReason::Aborted => Some("run interrupted".to_owned()),
        StopReason::Error => Some(
            assistant
                .error_message
                .clone()
                .unwrap_or_else(|| "provider error".to_owned()),
        ),
        _ => None,
    }
}

fn extract_assistant_text(outcome: &PromptOutcome, deferred_for_approval: bool) -> Option<String> {
    if deferred_for_approval {
        return None;
    }
    let PromptOutcome::Agent(agent_outcome) = outcome else {
        return None;
    };
    let assistant = agent_outcome
        .new_messages
        .iter()
        .rev()
        .find_map(|msg| match msg {
            Message::Assistant(assistant) => Some(assistant),
            _ => None,
        })?;
    let text = assistant
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

const SYNTHETIC_CLOCK_CEILING_MS: i64 = 1_000_000_000_000;

fn resolve_claim_now_ms(claim_ts_ms: i64) -> i64 {
    if claim_ts_ms > 0 && claim_ts_ms < SYNTHETIC_CLOCK_CEILING_MS {
        claim_ts_ms
    } else {
        pi_utils::time::unix_timestamp_ms().max(claim_ts_ms)
    }
}

fn advance_claim_now_ms(start_now_ms: i64) -> i64 {
    if start_now_ms > 0 && start_now_ms < SYNTHETIC_CLOCK_CEILING_MS {
        start_now_ms
    } else {
        pi_utils::time::unix_timestamp_ms().max(start_now_ms)
    }
}

fn permission_config_from_settings(perms: &pi_settings::PermissionsSettings) -> PermissionConfig {
    let mode = perms
        .default_mode
        .as_deref()
        .and_then(|raw| raw.parse::<OwnerPermissionMode>().ok())
        .unwrap_or_default();
    PermissionConfig::new(
        mode,
        PermissionRuleSet {
            deny: perms.deny.clone(),
            ask: perms.ask.clone(),
            allow: perms.allow.clone(),
        },
    )
}

fn build_rule_persister(
    settings: SettingsManager,
    shared_config: Arc<std::sync::RwLock<PermissionConfig>>,
) -> RulePersister {
    Arc::new(move |rule: &str| {
        settings
            .add_global_allow_permission_rule(rule)
            .map_err(|err| DaemonError::InvalidInput(err.to_string()))?;
        shared_config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .rules
            .add_allow_rule(rule);
        Ok(())
    })
}
