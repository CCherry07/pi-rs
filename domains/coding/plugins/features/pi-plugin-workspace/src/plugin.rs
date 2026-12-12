use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use pi_core::{ContentBlock, TextContent};
use pi_plugin::{
    AgentPluginContext, BeforeAgentStartEvent, BeforeAgentStartPatch, CoreError, Plugin,
    PluginError, PluginId, RegisterContext, SessionCompactEvent, SessionPluginContext,
    ToolCallEvent, ToolCallPatch, ToolResultEvent, ToolResultPatch,
};
use pi_plugin_bash::{BashPresenter, BashTool};
use pi_plugin_edit::{EditPresenter, EditTool};
use pi_plugin_find::{FindPresenter, FindTool};
use pi_plugin_grep::{GrepPresenter, GrepTool};
use pi_plugin_ls::{LsPresenter, LsTool};
use pi_plugin_read::{ReadPresenter, ReadTool};
use pi_plugin_write::{WritePresenter, WriteTool};
use pi_tool_support::resolve_to_cwd;
use pi_workspace::{CodingContextExt, WorkspaceSnapshot, WorkspaceSpec};

use crate::command::WorkspaceCommand;
use crate::config::{
    NamedWorkspacePreset, WorkspaceAccessMode, WorkspaceConfig, WorkspaceContextFile,
    WorkspaceRootEntry, canonical_or_lexical,
};
use crate::confinement::check_tool_call_confinement;
use crate::context::{
    discover_context_files_for_target, discover_workspace_context_files,
    find_root_context_file_name, render_context_files, render_lazy_context_files,
    render_workspace_instructions,
};
use crate::tools::{PathArgRequirement, WorkspaceBoundTool, WorkspacePathGuard};

/// Programmable workspace plugin (`pi.workspace`) supporting path confinement,
/// repository instruction discovery (`AGENTS.md` / `CLAUDE.md`), multi-root prompt
/// guidance, `/workspace` inspection, and tiered filesystem toolsets.
#[derive(Debug, Clone, Default)]
pub struct WorkspacePlugin {
    config: WorkspaceConfig,
    /// Canonical paths of supplemental instruction files already injected in this generation.
    injected_context_files: Arc<Mutex<HashSet<PathBuf>>>,
}

/// Compatibility alias retained for existing callers.
pub type WorkspacePromptPlugin = WorkspacePlugin;

impl WorkspacePlugin {
    /// Creates a `ContextOnly` overlay plugin inheriting the runtime generation's `WorkspaceSnapshot`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a Coding host workspace plugin (inherits generation workspace + registers `/workspace`).
    pub fn coding_host(confine_to_roots: bool) -> Self {
        Self {
            config: WorkspaceConfig {
                confine_to_roots,
                lazy_root_context_files: true,
                register_command: true,
                ..WorkspaceConfig::default()
            },
            injected_context_files: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Creates a programmable workspace anchored at `cwd` for SDK agents.
    pub fn local(cwd: impl Into<PathBuf>) -> Self {
        Self {
            config: WorkspaceConfig::local(cwd),
            injected_context_files: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Creates a programmable workspace from a pre-built [`WorkspaceSpec`].
    pub fn from_spec(spec: WorkspaceSpec) -> Self {
        Self {
            config: WorkspaceConfig::from_spec(spec),
            injected_context_files: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Creates a plugin from an explicit [`WorkspaceConfig`].
    pub fn from_config(config: WorkspaceConfig) -> Self {
        Self {
            config,
            injected_context_files: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Appends an additional named workspace root.
    pub fn add_root(mut self, name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        self.config
            .additional_roots
            .push(WorkspaceRootEntry::new(name, path));
        self
    }

    /// Appends an additional workspace root whose display name defaults to its directory basename.
    pub fn add_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.config
            .additional_roots
            .push(WorkspaceRootEntry::from_path(path));
        self
    }

    /// Selects `ContextOnly` mode (prompt injection only, no tools registered).
    pub fn context_only(mut self) -> Self {
        self.config.access_mode = WorkspaceAccessMode::ContextOnly;
        self
    }

    /// Selects `ReadOnly` mode (`read`, `grep`, `find`, `ls` bound to this workspace).
    pub fn read_only(mut self) -> Self {
        self.config.access_mode = WorkspaceAccessMode::ReadOnly;
        self
    }

    /// Selects `ReadWrite` mode (`read`, `write`, `edit`, `grep`, `find`, `ls` bound to this workspace).
    pub fn read_write(mut self) -> Self {
        self.config.access_mode = WorkspaceAccessMode::ReadWrite;
        self
    }

    /// Enforces symlink-safe root confinement on all tools registered by this plugin.
    pub fn confine_to_roots(mut self, enabled: bool) -> Self {
        self.config.confine_to_roots = enabled;
        self
    }

    /// Registers `bash` alongside `ReadWrite` tools (rejected if `confine_to_roots` is enabled).
    pub fn with_bash(mut self, enabled: bool) -> Self {
        self.config.enable_bash = enabled;
        self
    }

    /// Automatically discovers `AGENTS.override.md`, `AGENTS.md`, and `CLAUDE.md` in the workspace.
    pub fn load_context_files(mut self, enabled: bool) -> Self {
        self.config.discover_context_files = enabled;
        self
    }

    /// Lazily injects supplemental root `AGENTS.md` / `CLAUDE.md` files on first tool access.
    pub fn lazy_root_context_files(mut self, enabled: bool) -> Self {
        self.config.lazy_root_context_files = enabled;
        self
    }

    /// Attaches an inline repository instruction block without disk discovery.
    pub fn context_file(mut self, path: impl Into<PathBuf>, content: impl Into<String>) -> Self {
        self.config.inline_context_files.push(WorkspaceContextFile {
            path: path.into(),
            content: content.into(),
        });
        self
    }

    /// Records the human-readable description of the active workspace preset.
    pub fn active_workspace_description(mut self, description: impl Into<String>) -> Self {
        let description = description.into();
        let trimmed = description.trim();
        self.config.active_workspace_description =
            (!trimmed.is_empty()).then(|| trimmed.to_owned());
        self
    }

    /// Attaches workspace-level cross-repository instructions injected into the system prompt.
    pub fn workspace_instructions(
        mut self,
        path: impl Into<PathBuf>,
        content: impl Into<String>,
    ) -> Self {
        let content = content.into();
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            self.config.workspace_instructions = Some(WorkspaceContextFile {
                path: path.into(),
                content: trimmed.to_owned(),
            });
        }
        self
    }

    /// Registers the `/workspace` inspection and switching slash command.
    pub fn with_command(mut self, enabled: bool) -> Self {
        self.config.register_command = enabled;
        self
    }

    /// Records the active preset name from `workspaces.json`.
    pub fn active_workspace_name(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.config.active_workspace_name = (!name.trim().is_empty()).then_some(name);
        self
    }

    /// Configures the `<agent_dir>/workspaces.json` path used by `/workspace` for listing and switching.
    pub fn workspaces_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.config.workspaces_file = Some(path.into());
        self
    }

    /// Attaches a workspace catalog snapshot for generation-local `/workspace` completions and in-memory switching.
    pub fn configured_workspaces(mut self, workspaces: Vec<NamedWorkspacePreset>) -> Self {
        self.config.configured_workspaces = workspaces;
        self
    }

    pub fn config(&self) -> &WorkspaceConfig {
        &self.config
    }
}

#[pi_plugin::plugin]
impl Plugin for WorkspacePlugin {
    fn id(&self) -> PluginId {
        PluginId::new("pi.workspace")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        if self.config.confine_to_roots && self.config.enable_bash {
            return Err(CoreError::Plugin(PluginError::Registration(
                "cannot enable bash tool on a confined WorkspacePlugin because shell commands are not path-sandboxed"
                    .into(),
            )));
        }

        let explicit_spec = self
            .config
            .resolve_explicit_spec()
            .map_err(|error| CoreError::Plugin(PluginError::Registration(error.to_string())))?;

        if self.config.access_mode != WorkspaceAccessMode::ContextOnly {
            let guard = WorkspacePathGuard::from_optional(
                explicit_spec.clone().map(WorkspaceSnapshot::from),
                self.config.confine_to_roots,
            );

            context.register_tool(Arc::new(WorkspaceBoundTool::new(
                ReadTool,
                guard.clone(),
                PathArgRequirement::Required,
            )))?;
            context.register_tool_presenter(Arc::new(ReadPresenter));
            context.register_tool(Arc::new(WorkspaceBoundTool::new(
                GrepTool,
                guard.clone(),
                PathArgRequirement::OptionalDefaultCwd,
            )))?;
            context.register_tool_presenter(Arc::new(GrepPresenter));
            context.register_tool(Arc::new(WorkspaceBoundTool::new(
                FindTool,
                guard.clone(),
                PathArgRequirement::OptionalDefaultCwd,
            )))?;
            context.register_tool_presenter(Arc::new(FindPresenter));
            context.register_tool(Arc::new(WorkspaceBoundTool::new(
                LsTool,
                guard.clone(),
                PathArgRequirement::OptionalDefaultCwd,
            )))?;
            context.register_tool_presenter(Arc::new(LsPresenter));

            if self.config.access_mode == WorkspaceAccessMode::ReadWrite {
                context.register_tool(Arc::new(WorkspaceBoundTool::new(
                    WriteTool,
                    guard.clone(),
                    PathArgRequirement::Required,
                )))?;
                context.register_tool_presenter(Arc::new(WritePresenter));
                context.register_tool(Arc::new(WorkspaceBoundTool::new(
                    EditTool,
                    guard.clone(),
                    PathArgRequirement::Required,
                )))?;
                context.register_tool_presenter(Arc::new(EditPresenter));
                if self.config.enable_bash {
                    context.register_tool(Arc::new(WorkspaceBoundTool::new(
                        BashTool,
                        guard,
                        PathArgRequirement::None,
                    )))?;
                    context.register_tool_presenter(Arc::new(BashPresenter));
                }
            }
        }

        if self.config.register_command {
            let command = Arc::new(WorkspaceCommand {
                explicit_spec,
                confine_to_roots: self.config.confine_to_roots,
                active_workspace_name: self.config.active_workspace_name.clone(),
                active_workspace_description: self.config.active_workspace_description.clone(),
                active_workspace_settings: self.config.active_workspace_settings.clone(),
                workspaces_file: self.config.workspaces_file.clone(),
                configured_workspaces: self.config.configured_workspaces.clone(),
            });
            let completions = command.argument_completions();
            context.register_command_with_completions(command, completions)?;
        }

        Ok(())
    }

    async fn before_agent_start(
        &self,
        context: AgentPluginContext,
        event: BeforeAgentStartEvent,
    ) -> Result<BeforeAgentStartPatch, PluginError> {
        let explicit_spec = self
            .config
            .resolve_explicit_spec()
            .map_err(|error| PluginError::Failure(error.to_string()))?;
        let active_spec: Cow<'_, WorkspaceSpec> = match explicit_spec.as_ref() {
            Some(spec) => Cow::Borrowed(spec),
            None => Cow::Owned(
                context
                    .require_workspace()
                    .map_err(|error| PluginError::Failure(error.to_string()))?
                    .spec()
                    .clone(),
            ),
        };

        let mut sections = Vec::new();
        let mut contributions = Vec::new();

        if active_spec.roots().len() >= 2 {
            // Quote values so directory names and paths remain on one line even with newlines.
            let cwd = serde_json::to_string(active_spec.cwd())
                .map_err(|error| PluginError::Failure(error.to_string()))?;
            let show_lazy_hints =
                self.config.lazy_root_context_files && !self.config.discover_context_files;
            let roots = active_spec
                .roots()
                .iter()
                .map(|root| {
                    let is_primary = root.id == *active_spec.primary_root_id();
                    let primary_tag = if is_primary { " (primary)" } else { "" };
                    let mut line = format!(
                        "- {}{}: {}",
                        serde_json::to_string(&root.name)?,
                        primary_tag,
                        serde_json::to_string(&root.path)?
                    );
                    if let Some(description) = root.description.as_deref() {
                        let single_line = description.replace(['\r', '\n'], " ");
                        let trimmed = single_line.trim();
                        if !trimmed.is_empty() {
                            line.push_str(" — ");
                            line.push_str(trimmed);
                        }
                    }
                    if show_lazy_hints
                        && !is_primary
                        && let Some(filename) = find_root_context_file_name(&root.path)
                    {
                        line.push_str(&format!(" [{filename}]"));
                    }
                    Ok(line)
                })
                .collect::<Result<Vec<_>, serde_json::Error>>()
                .map_err(|error| PluginError::Failure(error.to_string()))?
                .join("\n");

            let mut header_lines = Vec::new();
            if let Some(name) = self.config.active_workspace_name.as_deref() {
                let quoted_name = serde_json::to_string(name)
                    .map_err(|error| PluginError::Failure(error.to_string()))?;
                let mut ws_line = format!("Workspace: {quoted_name}");
                if let Some(description) = self.config.active_workspace_description.as_deref() {
                    let single_line = description.replace(['\r', '\n'], " ");
                    let trimmed = single_line.trim();
                    if !trimmed.is_empty() {
                        ws_line.push_str(" — ");
                        ws_line.push_str(trimmed);
                    }
                }
                header_lines.push(ws_line);
            }
            header_lines.push(format!("Working directory: {cwd}"));
            header_lines.push(format!("Workspace roots:\n{roots}"));

            let mut block = format!(
                "{}\n\nRelative paths and default tool searches (grep, find, ls) resolve from the working directory. Pass an absolute path from the listed workspace roots to inspect or edit other repositories.",
                header_lines.join("\n")
            );
            if self.config.confine_to_roots {
                block.push_str(" File tool access is confined to the listed workspace roots.");
            }
            sections.push(block);
        } else if self.config.inject_single_root_cwd {
            let cwd = serde_json::to_string(active_spec.cwd())
                .map_err(|error| PluginError::Failure(error.to_string()))?;
            let mut block = format!(
                "Working directory: {cwd}\nRelative paths resolve from the working directory."
            );
            if self.config.confine_to_roots {
                block.push_str(" File tool access is confined to this workspace directory.");
            }
            sections.push(block);
        }

        if let Some(instructions) = &self.config.workspace_instructions {
            let (rendered, contribution) = render_workspace_instructions(instructions);
            sections.push(rendered);
            contributions.push(contribution);
        }

        let mut context_files = self.config.inline_context_files.clone();
        if self.config.discover_context_files {
            context_files.extend(discover_workspace_context_files(&active_spec));
        }
        let (rendered_context, context_contributions) = render_context_files(&context_files);
        if let Some(rendered_context) = rendered_context {
            sections.push(rendered_context);
        }
        contributions.extend(context_contributions);

        let suffix = sections.join("\n\n");
        if let Some(state) = &event.prompt_state {
            if let Some(next_state) = state
                .set_section("workspace", (!suffix.is_empty()).then_some(suffix.as_str()))
                .map_err(PluginError::Failure)?
            {
                return Ok(BeforeAgentStartPatch {
                    prompt_state: Some(next_state),
                    prompt_contributions: if state.is_explicitly_forced() {
                        Vec::new()
                    } else {
                        contributions
                    },
                    ..BeforeAgentStartPatch::default()
                });
            }
            if state.is_explicitly_forced() || suffix.is_empty() {
                return Ok(BeforeAgentStartPatch::default());
            }
            return Ok(BeforeAgentStartPatch {
                prompt_state: Some(state.with_transient_suffix(suffix)),
                prompt_contributions: contributions,
                ..BeforeAgentStartPatch::default()
            });
        }

        if suffix.is_empty() {
            return Ok(BeforeAgentStartPatch::default());
        }

        let system_prompt = if event.system_prompt.is_empty() {
            suffix
        } else {
            format!("{}\n\n{suffix}", event.system_prompt)
        };

        Ok(BeforeAgentStartPatch {
            system_prompt: Some(system_prompt),
            prompt_contributions: contributions,
            ..BeforeAgentStartPatch::default()
        })
    }

    async fn tool_call(
        &self,
        context: AgentPluginContext,
        event: ToolCallEvent,
    ) -> Result<ToolCallPatch, PluginError> {
        check_tool_call_confinement(&self.config, &context, &event)
    }

    async fn tool_result(
        &self,
        context: AgentPluginContext,
        event: ToolResultEvent,
    ) -> Result<ToolResultPatch, PluginError> {
        if !self.config.lazy_root_context_files
            || self.config.discover_context_files
            || event.result.is_error
            || event.interrupted
        {
            return Ok(ToolResultPatch::default());
        }

        if !matches!(
            event.tool_call.name.as_str(),
            "read" | "write" | "edit" | "hashline_edit" | "grep" | "find" | "ls"
        ) {
            return Ok(ToolResultPatch::default());
        }

        let parsed: serde_json::Value =
            serde_json::from_str(event.validated_args.get()).unwrap_or(serde_json::Value::Null);
        let Some(requested) = parsed
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())
        else {
            return Ok(ToolResultPatch::default());
        };

        let explicit_spec = self
            .config
            .resolve_explicit_spec()
            .map_err(|error| PluginError::Failure(error.to_string()))?;
        let active_spec: Cow<'_, WorkspaceSpec> = match explicit_spec.as_ref() {
            Some(spec) => Cow::Borrowed(spec),
            None => Cow::Owned(
                context
                    .require_workspace()
                    .map_err(|error| PluginError::Failure(error.to_string()))?
                    .spec()
                    .clone(),
            ),
        };
        if active_spec.roots().len() < 2 {
            return Ok(ToolResultPatch::default());
        }

        let Ok(lexical) = resolve_to_cwd(active_spec.cwd(), requested) else {
            return Ok(ToolResultPatch::default());
        };
        let resolved = canonical_or_lexical(&lexical);

        // Match the deepest (longest-prefix) workspace root containing the accessed path.
        let matched_root = active_spec
            .roots()
            .iter()
            .filter_map(|root| {
                let root_canonical = canonical_or_lexical(&root.path);
                resolved
                    .starts_with(&root_canonical)
                    .then_some((root_canonical.components().count(), root))
            })
            .max_by_key(|(depth, _)| *depth)
            .map(|(_, root)| root);

        let Some(root) = matched_root else {
            return Ok(ToolResultPatch::default());
        };
        if root.id == *active_spec.primary_root_id() {
            return Ok(ToolResultPatch::default());
        }

        let discovered = discover_context_files_for_target(&resolved, &root.path);
        if discovered.is_empty() {
            return Ok(ToolResultPatch::default());
        }

        let new_files: Vec<WorkspaceContextFile> = {
            let mut injected = self
                .injected_context_files
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            discovered
                .into_iter()
                .filter(|file| injected.insert(canonical_or_lexical(&file.path)))
                .collect()
        };

        if new_files.is_empty() {
            return Ok(ToolResultPatch::default());
        }

        let mut content = event.result.content;
        content.push(ContentBlock::Text(TextContent::new(
            render_lazy_context_files(&root.name, &new_files),
        )));

        Ok(ToolResultPatch {
            content: Some(content),
            structured_content: event.result.structured_content,
            ..ToolResultPatch::default()
        })
    }

    async fn session_compact(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionCompactEvent,
    ) -> Result<(), PluginError> {
        if let Ok(mut injected) = self.injected_context_files.lock() {
            injected.clear();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pi_workspace::{
        WorkspaceRoot, WorkspaceRootId, WorkspaceRootOwnership, workspace_environment,
    };

    use super::*;

    #[tokio::test]
    async fn roots_are_described_per_run_without_accumulating_in_base_prompt() {
        let mut primary = WorkspaceRoot::external("internal-app-id", "app", "/app");
        primary.ownership = WorkspaceRootOwnership::ManagedWorktree {
            source_root: "/source-repository".into(),
        };
        let spec = WorkspaceSpec::new(
            vec![
                primary,
                WorkspaceRoot::external("internal-shared-id", "shared\nfiles", "/shared"),
            ],
            WorkspaceRootId::new("internal-app-id"),
            "/app/src",
        )
        .unwrap();
        let epoch = pi_plugin::PluginContextEpoch::with_env(
            Arc::new(pi_plugin::UnavailablePluginContext),
            workspace_environment(spec.snapshot()),
        );
        let driver = pi_plugin::PluginDriver::new_with_context(
            vec![Arc::new(WorkspacePlugin::new())],
            epoch,
        )
        .unwrap();
        let event = BeforeAgentStartEvent {
            prompt_state: None,
            system_prompt: "base".into(),
            input_messages: vec![],
            active_tools: vec![],
            provider_id: pi_core::ProviderId::new("scripted"),
            model_id: pi_core::ModelId::new("test"),
        };
        for _ in 0..2 {
            let result = driver
                .before_agent_start(
                    &pi_core::RunId::next(),
                    &pi_core::AbortHandle::new().1,
                    event.clone(),
                )
                .await
                .unwrap();
            let prompt = result.system_prompt.unwrap();
            assert_eq!(
                prompt,
                "base\n\nWorking directory: \"/app/src\"\nWorkspace roots:\n- \"app\" (primary): \"/app\"\n- \"shared\\nfiles\": \"/shared\"\n\nRelative paths and default tool searches (grep, find, ls) resolve from the working directory. Pass an absolute path from the listed workspace roots to inspect or edit other repositories."
            );
        }
        assert_eq!(event.system_prompt, "base");
    }
}
