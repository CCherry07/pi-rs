use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use pi_core::{ContentBlock, ImageContent, PluginId};
use pi_daemon_kernel::{
    ApprovalGatePlugin, ChannelThreadContextTool, CheckpointSaveTool, DurableOutbox, InboxClaim,
    NOTIFICATION_LEDGER_WINDOW_MS, OutboxSendTool, RunOutboxContext,
};
use pi_media::image::{ImagePolicy, detect_mime_type, process_image};
use pi_plugin::channel::{
    ChannelPluginDriver, ControlAction, InboundAttachment, InboundEnvelope, InboundKind, ThreadKey,
};
use pi_plugin::{
    AgentEndEvent, AgentPluginContext, BeforeAgentStartEvent, BeforeAgentStartPatch, Plugin,
    PluginError, RegisterContext, RegistriesBuilder, SessionPluginContext, SessionStartEvent, Tool,
    ToolCallBlock, ToolCallEvent, ToolCallPatch, ToolResultEvent, ToolResultPatch,
};
use pi_plugin_bash::{BashToolOptions, ConfiguredBashPlugin};
use pi_plugin_edit::EditPlugin;
use pi_plugin_find::FindPlugin;
use pi_plugin_grep::ConfiguredGrepPlugin;
use pi_plugin_hashline_edit::HashlineEditPlugin;
use pi_plugin_ls::LsPlugin;
use pi_plugin_powershell::PowerShellPlugin;
use pi_plugin_read::ConfiguredReadPlugin;
use pi_plugin_workspace::NamedWorkspacePreset;
use pi_plugin_write::WritePlugin;

use super::tool_fence::{
    DaemonBoundTool, DaemonDynamicScheduleTool, PathArgMode, check_daemon_tool_confinement,
    is_personal_notes_args,
};
use super::workspace_tool::{DaemonSessionState, WorkspaceEnterMode, WorkspaceEnterTool};
use super::worktrees::ManagedWorktreeService;

const DAEMON_SESSION_PLUGIN_ID: &str = "pi-coding-daemon-session";
const MAX_INBOUND_IMAGE_READ_BYTES: u64 = 20 * 1024 * 1024;

const STOCK_CODING_PREAMBLE: &str = "You are a coding assistant running inside pi, a coding agent harness. Help users inspect files, run commands, and modify code.";

const DAEMON_PREAMBLE: &str = "You are an Always-On personal agent running inside pi-daemon. You sleep at zero cost between events and wake for short, discrete runs triggered by owner messages, timers, or external alerts.";

const DREAMING_PREAMBLE: &str = "You are running a background Dreaming memory-consolidation pass inside pi-daemon. Curate durable topic notes in notes/ and keep index.md concise without sending external notifications.";

const DAEMON_RUNTIME_SECTION: &str = "\
<daemon_runtime>
## Unattended Daemon Execution Guidance
- **Three run outcomes (quiet by default)**:
  1. *Reply or Outbox delivery*: On direct owner `Prompt` turns, your final text reply is delivered automatically to the conversation thread — call `outbox_send` only when attaching files or sending a separate structured alert (never double-send), and use `channel_thread_context` when thread history is needed. On background wakes (`TimerWake`, `Alert`), plain text output is never delivered — call `outbox_send` only for genuinely new, actionable findings not already covered in the 48h Outbox ledger.
  2. *Deferred approval*: Sensitive actions automatically suspend the run and send an approval card at zero token cost while asleep. Never attempt workarounds to bypass permission gates, and never modify `instructions.md` on background wakes.
  3. *Deliberate silence*: When an inspection is healthy, routine, or unchanged since the 48h Outbox ledger, finish silently without calling `outbox_send`.
- **Sleep instead of polling**: Never block with `sleep` loops in `bash` or `powershell` waiting on CI, builds, or external state; call `checkpoint_save` (`summary` + `waiting_for`), schedule a `follow_up` wake via `schedule`, and end the run immediately.
- **Tool & repository discipline**: Prefer direct read-only tools (`read`, `grep`, `find`, `ls`, `workspace_enter`, and single or `&&`-chained read-only `bash` diagnostics such as `git status && git log -n 3`) for inspection and queries. Avoid using `codemode` for routine read-only checks; `codemode` requires explicit owner approval in unattended daemon mode. When inspecting or editing a repository before any workspace is entered, call `workspace_enter` with a configured preset (`read_only` for inspection, `isolated_worktree` for edits).
- **Lean Wakeup memory**: Consult the injected `index.md` routing table first, then open specific files under `notes/*.md` on demand instead of guessing; update `notes/<topic>.md` in place for durable facts and keep `index.md` to concise one-line summaries (`<= 4 KB`).
</daemon_runtime>";

fn strip_top_level_xml_section(prompt: &str, tag: &str) -> String {
    let open = format!("<{tag}>\n");
    let close = format!("\n</{tag}>");
    let mut current = prompt.to_owned();

    loop {
        let mut found = None;
        let mut search_from = 0;
        while let Some(rel_idx) = current[search_from..].find(&open) {
            let start = search_from + rel_idx;
            let at_boundary = start == 0 || current[..start].ends_with("\n\n");
            if at_boundary && let Some(rel_end) = current[start + open.len()..].find(&close) {
                let end = start + open.len() + rel_end + close.len();
                let end_at_boundary = end == current.len() || current[end..].starts_with("\n\n");
                if end_at_boundary {
                    found = Some((start, end));
                    break;
                }
            }
            search_from = start + open.len();
        }

        let Some((start, end)) = found else {
            break;
        };

        if start == 0 && end == current.len() {
            current.clear();
            break;
        } else if start == 0 {
            current.replace_range(0..end + 2, "");
        } else {
            current.replace_range(start - 2..end, "");
        }
    }

    current
}

/// Reshapes the Coding-domain base system prompt into a lean Always-On Daemon static prefix:
/// replaces the stock interactive CLI preamble (preserving custom `SYSTEM.md` preambles),
/// strips interactive TUI `<docs>` wakeup tax and static `<cwd>`, preserves `<tools>`, `<rules>`,
/// `<project_context>`, and `<skills>`, and appends the static `<daemon_runtime>` contract on
/// non-Dreaming runs.
pub(super) fn reshape_base_system_prompt_for_daemon(base_prompt: &str, is_dream: bool) -> String {
    let replaced_preamble = if let Some(rest) = base_prompt.strip_prefix(STOCK_CODING_PREAMBLE) {
        let preamble = if is_dream {
            DREAMING_PREAMBLE
        } else {
            DAEMON_PREAMBLE
        };
        format!("{preamble}{rest}")
    } else {
        base_prompt.to_owned()
    };

    let without_docs = strip_top_level_xml_section(&replaced_preamble, "docs");
    let mut cleaned = strip_top_level_xml_section(&without_docs, "cwd")
        .trim()
        .to_owned();

    if !is_dream {
        if !cleaned.is_empty() {
            cleaned.push_str("\n\n");
        }
        cleaned.push_str(DAEMON_RUNTIME_SECTION);
    }

    cleaned
}

pub(super) struct DaemonSessionPlugin {
    pub(super) state: Arc<DaemonSessionState>,
    pub(super) outbox: DurableOutbox,
    pub(super) worktrees: ManagedWorktreeService,
    pub(super) channel_driver: Option<Arc<ChannelPluginDriver>>,
    pub(super) bound_thread: ThreadKey,
    pub(super) extra_presets: Arc<BTreeMap<String, NamedWorkspacePreset>>,
    pub(super) frozen_prefix: Arc<[String]>,
    pub(super) auto_resize_images: bool,
    pub(super) has_hashline: bool,
    pub(super) has_schedule: bool,
    pub(super) bash_options: BashToolOptions,
}

#[pi_plugin::plugin]
impl Plugin for DaemonSessionPlugin {
    fn id(&self) -> PluginId {
        PluginId::new(DAEMON_SESSION_PLUGIN_ID)
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        let is_dream = pi_daemon_kernel::is_dream_thread(&self.bound_thread);

        if !is_dream {
            // 1. Register `outbox_send` and `checkpoint_save` bound to the live `RunOutboxContext`.
            let outbox_tool: Arc<dyn Tool> = Arc::new(DaemonBoundTool::new(
                Arc::new(OutboxSendTool::new(self.outbox.clone())),
                Arc::clone(&self.state),
                PathArgMode::None,
            ));
            context.register_tool(outbox_tool)?;

            let checkpoint_tool: Arc<dyn Tool> = Arc::new(DaemonBoundTool::new(
                Arc::new(CheckpointSaveTool::new(self.outbox.clone())),
                Arc::clone(&self.state),
                PathArgMode::None,
            ));
            context.register_tool(checkpoint_tool)?;

            // 2. Register `channel_thread_context` when a `ChannelPluginDriver` is attached.
            if let Some(ref driver) = self.channel_driver {
                let raw_ctx_tool = ChannelThreadContextTool::new(Arc::clone(driver))
                    .with_default_thread(self.bound_thread.clone());
                let ctx_tool: Arc<dyn Tool> = Arc::new(DaemonBoundTool::new(
                    Arc::new(raw_ctx_tool),
                    Arc::clone(&self.state),
                    PathArgMode::None,
                ));
                context.register_tool(ctx_tool)?;
            }

            // 3. Register `workspace_enter`.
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
            Arc::new(WritePlugin),
            Arc::new(EditPlugin),
            Arc::new(ConfiguredBashPlugin::new(self.bash_options.clone())),
            Arc::new(PowerShellPlugin),
        ];
        if self.has_hashline {
            builtin_plugins.push(Arc::new(HashlineEditPlugin));
        }
        let (_driver, builtin_registries) =
            RegistriesBuilder::new().register_plugins(builtin_plugins)?;

        let mut override_specs = vec![
            ("read", PathArgMode::ReadRequired),
            ("grep", PathArgMode::OptionalDefaultCwd),
            ("find", PathArgMode::OptionalDefaultCwd),
            ("ls", PathArgMode::OptionalDefaultCwd),
            ("write", PathArgMode::MutatingRequired),
            ("edit", PathArgMode::MutatingRequired),
            ("bash", PathArgMode::None),
            ("powershell", PathArgMode::None),
        ];
        if self.has_hashline {
            override_specs.push(("hashline_edit", PathArgMode::MutatingRequired));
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

        if !is_dream && self.has_schedule {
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

        let is_dream = pi_daemon_kernel::is_dream_thread(&self.bound_thread);
        let is_background_wake = self.state.is_background_wake();
        let mut sections = Vec::new();

        // 1. Live per-wake disposition and working-directory context (always placed after the
        //    static prefix so Prompt Prefix Cache hits 100% of base + `<daemon_runtime>` + persona).
        if !is_dream {
            let wake_mode_line = if is_background_wake {
                "- Wake mode: background wake (`TimerWake` / `Alert` — Silent Run by default; plain text is not delivered, call `outbox_send` only for genuinely new, actionable findings)"
            } else {
                "- Wake mode: direct owner prompt (final text response is delivered automatically to this thread)"
            };
            if ws_state.workspace_name.is_some() {
                sections.push(format!("## Active Wake Context\n{wake_mode_line}"));
            } else {
                sections.push(format!(
                    "## Active Wake Context\n\
                     {wake_mode_line}\n\
                     - Active working directory: {} (personal daemon home; call `workspace_enter` before reading or editing a repository)",
                    ws_state.snapshot.cwd().display()
                ));
            }
        }

        // 2. If the session has promoted into a repository via `workspace_enter`, inject
        //    the live entered working directory, branch, and repository instructions per run.
        if !is_dream && let Some(ref ws_name) = ws_state.workspace_name {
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

        // 3. Inject bounded `<agent_dir>/daemon/home/index.md` summary + `notes/` path guidance.
        let index_section = self
            .state
            .home_memory
            .render_wakeup_index_section()
            .map_err(|err| PluginError::Failure(err.to_string()))?;
        sections.push(index_section);

        // 4. Inject 48h rolling Outbox anti-nag notification ledger + `TaskCheckpoint`
        //    (omitted in Dreaming passes).
        if !is_dream {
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
        }

        let frozen_prefix = Arc::clone(&self.frozen_prefix);
        let compose = move |base: &str| {
            let reshaped_base = reshape_base_system_prompt_for_daemon(base, is_dream);
            if reshaped_base.is_empty() && frozen_prefix.is_empty() && sections.is_empty() {
                return String::new();
            }
            let mut parts = Vec::with_capacity(1 + frozen_prefix.len() + sections.len());
            if !reshaped_base.is_empty() {
                parts.push(reshaped_base);
            }
            parts.extend(frozen_prefix.iter().cloned());
            parts.extend(sections.iter().cloned());
            parts.join("\n\n")
        };

        if let Some(state) = &event.prompt_state {
            if state.is_explicitly_forced() {
                let system_prompt = compose(&event.system_prompt);
                let next_state = if system_prompt.is_empty() {
                    state.clone().without_section_updates()
                } else {
                    state
                        .clone()
                        .without_section_updates()
                        .with_text(system_prompt)
                };
                return Ok(BeforeAgentStartPatch {
                    prompt_state: Some(next_state),
                    ..BeforeAgentStartPatch::default()
                });
            }
            return Ok(BeforeAgentStartPatch {
                prompt_state: Some(state.with_transient_transform(
                    "daemon:wakeup",
                    true,
                    Arc::new(compose),
                )),
                ..BeforeAgentStartPatch::default()
            });
        }

        let system_prompt = compose(&event.system_prompt);
        if system_prompt.is_empty() {
            return Ok(BeforeAgentStartPatch::default());
        }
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
            &self.state.home_memory,
            self.state.is_background_wake(),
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

/// Adapts [`ApprovalGatePlugin`] so warm cached [`pi::session::PiSession`]s dynamically receive
/// the live per-wake [`RunOutboxContext`] (`now_ms`, `target`, `source_thread`, and promoted
/// `workspace_enter` `workspace`) via `AgentPluginContext::with_env` without requiring session
/// reloads between wakes.
pub(super) struct DaemonLiveApprovalGatePlugin {
    pub(super) inner: ApprovalGatePlugin,
    pub(super) state: Arc<DaemonSessionState>,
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
        let ws_snapshot = self
            .state
            .workspace
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if ws_snapshot.mode == Some(WorkspaceEnterMode::ReadOnly) {
            // In `read_only` mode, mutating file tools targeting repository paths are synchronously
            // blocked by `DaemonSessionPlugin` rather than deferred for approval; exclude them from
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
                        && matches!(call.name.as_str(), "write" | "edit" | "hashline_edit")
                        && !is_personal_notes_args(
                            &self.state.home_memory,
                            ws_snapshot.snapshot.cwd(),
                            call.arguments.get(),
                        ) =>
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

pub(super) fn is_background_timer_or_alert_claim(claim: &InboxClaim) -> bool {
    !claim.envelopes.is_empty()
        && claim.envelopes.iter().all(|env| {
            matches!(
                env.kind,
                InboundKind::TimerWake { .. } | InboundKind::Alert { .. }
            )
        })
}

pub(super) async fn render_inbound_envelope(
    envelope: &InboundEnvelope,
) -> (String, Vec<ImageContent>) {
    match &envelope.kind {
        InboundKind::Prompt {
            text,
            attachments,
            workspace_hint,
            ..
        } => {
            let mut out = text.clone();
            let images = process_prompt_attachments(&mut out, attachments).await;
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

pub(super) fn render_coalesced_alerts(envelopes: &[InboundEnvelope]) -> String {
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
) -> Vec<ImageContent> {
    if attachments.is_empty() {
        return Vec::new();
    }
    let attachments_owned = attachments.to_vec();
    let (images, image_notes, file_hints) = tokio::task::spawn_blocking(move || {
        process_prompt_attachments_blocking(&attachments_owned)
    })
    .await
    .unwrap_or_else(|_| (Vec::new(), Vec::new(), Vec::new()));

    for note in image_notes {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&note);
    }

    if !file_hints.is_empty() {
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
) -> (Vec<ImageContent>, Vec<String>, Vec<String>) {
    let mut images = Vec::new();
    let mut image_notes = Vec::new();
    let mut file_hints = Vec::new();
    let policy = ImagePolicy::default();

    for att in attachments {
        let declared_image = att
            .mime_type
            .as_deref()
            .is_some_and(|mime| mime.trim().to_ascii_lowercase().starts_with("image/"));

        if let Some(local_path) = resolve_local_attachment_path(&att.uri_or_data) {
            let meta = fs::metadata(&local_path).ok();
            let is_readable_regular_file = meta.as_ref().is_some_and(|m| {
                m.is_file() && m.len() > 0 && m.len() <= MAX_INBOUND_IMAGE_READ_BYTES
            });
            let maybe_image_bytes = if is_readable_regular_file {
                if declared_image {
                    fs::read(&local_path).ok()
                } else if att.mime_type.is_none() {
                    fs::read(&local_path)
                        .ok()
                        .filter(|bytes| detect_mime_type(bytes).is_some())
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
                        image_notes.push(format!(
                            "[Image attachment `{}` could not be processed: {err}]",
                            att.name
                        ));
                    }
                }
                continue;
            }

            if declared_image {
                image_notes.push(format!(
                    "[Image attachment `{}` could not be read from local file]",
                    att.name
                ));
                continue;
            }
        }

        let mime = att
            .mime_type
            .as_deref()
            .map(|m| format!(" ({m})"))
            .unwrap_or_default();
        file_hints.push(format!("- {}{}: {}", att.name, mime, att.uri_or_data));
    }

    (images, image_notes, file_hints)
}
