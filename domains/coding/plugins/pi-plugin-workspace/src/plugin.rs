use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{WorkspaceSnapshot, WorkspaceSpec};
use pi_plugin::{
    AgentPluginContext, BeforeAgentStartEvent, BeforeAgentStartPatch, Command, CommandContext,
    CommandError, CommandOutcome, CommandSpec, CoreError, NoticeLevel, Plugin, PluginError,
    PluginId, RegisterContext, ToolCallBlock, ToolCallEvent, ToolCallPatch,
};
use pi_plugin_bash::BashTool;
use pi_plugin_edit::EditTool;
use pi_plugin_find::FindTool;
use pi_plugin_grep::GrepTool;
use pi_plugin_ls::LsTool;
use pi_plugin_read::ReadTool;
use pi_plugin_write::WriteTool;

use crate::config::{
    WorkspaceAccessMode, WorkspaceConfig, WorkspaceContextFile, WorkspaceRootEntry,
};
use crate::context::{discover_workspace_context_files, render_context_files};
use crate::tools::{PathArgRequirement, WorkspaceBoundTool, WorkspacePathGuard};

/// Programmable workspace plugin (`pi.workspace`) supporting path confinement,
/// repository instruction discovery (`AGENTS.md` / `CLAUDE.md`), multi-root prompt
/// guidance, `/workspace` inspection, and tiered filesystem toolsets.
#[derive(Debug, Clone, Default)]
pub struct WorkspacePlugin {
    config: WorkspaceConfig,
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
                register_command: true,
                ..WorkspaceConfig::default()
            },
        }
    }

    /// Creates a programmable workspace anchored at `cwd` for SDK agents.
    pub fn local(cwd: impl Into<PathBuf>) -> Self {
        Self {
            config: WorkspaceConfig::local(cwd),
        }
    }

    /// Creates a programmable workspace from a pre-built [`WorkspaceSpec`].
    pub fn from_spec(spec: WorkspaceSpec) -> Self {
        Self {
            config: WorkspaceConfig::from_spec(spec),
        }
    }

    /// Creates a plugin from an explicit [`WorkspaceConfig`].
    pub fn from_config(config: WorkspaceConfig) -> Self {
        Self { config }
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

    /// Attaches an inline repository instruction block without disk discovery.
    pub fn context_file(mut self, path: impl Into<PathBuf>, content: impl Into<String>) -> Self {
        self.config.inline_context_files.push(WorkspaceContextFile {
            path: path.into(),
            content: content.into(),
        });
        self
    }

    /// Registers the `/workspace` inspection slash command.
    pub fn with_command(mut self, enabled: bool) -> Self {
        self.config.register_command = enabled;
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
            context.register_tool(Arc::new(WorkspaceBoundTool::new(
                GrepTool,
                guard.clone(),
                PathArgRequirement::OptionalDefaultCwd,
            )))?;
            context.register_tool(Arc::new(WorkspaceBoundTool::new(
                FindTool,
                guard.clone(),
                PathArgRequirement::OptionalDefaultCwd,
            )))?;
            context.register_tool(Arc::new(WorkspaceBoundTool::new(
                LsTool,
                guard.clone(),
                PathArgRequirement::OptionalDefaultCwd,
            )))?;

            if self.config.access_mode == WorkspaceAccessMode::ReadWrite {
                context.register_tool(Arc::new(WorkspaceBoundTool::new(
                    WriteTool,
                    guard.clone(),
                    PathArgRequirement::Required,
                )))?;
                context.register_tool(Arc::new(WorkspaceBoundTool::new(
                    EditTool,
                    guard.clone(),
                    PathArgRequirement::Required,
                )))?;
                if self.config.enable_bash {
                    context.register_tool(Arc::new(WorkspaceBoundTool::new(
                        BashTool,
                        guard,
                        PathArgRequirement::None,
                    )))?;
                }
            }
        }

        if self.config.register_command {
            context.register_command(Arc::new(WorkspaceCommand {
                explicit_spec,
                confine_to_roots: self.config.confine_to_roots,
            }))?;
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
        let active_spec = explicit_spec
            .as_ref()
            .unwrap_or_else(|| context.workspace().spec());

        let mut sections = Vec::new();

        if active_spec.roots().len() >= 2 {
            // Quote values so directory names and paths remain on one line even with newlines.
            let cwd = serde_json::to_string(active_spec.cwd())
                .map_err(|error| PluginError::Failure(error.to_string()))?;
            let roots = active_spec
                .roots()
                .iter()
                .map(|root| {
                    Ok(format!(
                        "- {}: {}",
                        serde_json::to_string(&root.name)?,
                        serde_json::to_string(&root.path)?
                    ))
                })
                .collect::<Result<Vec<_>, serde_json::Error>>()
                .map_err(|error| PluginError::Failure(error.to_string()))?
                .join("\n");
            let mut block = format!(
                "Working directory: {cwd}\nWorkspace roots:\n{roots}\n\nRelative paths resolve from the working directory."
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

        let mut context_files = self.config.inline_context_files.clone();
        if self.config.discover_context_files {
            context_files.extend(discover_workspace_context_files(active_spec));
        }
        let (rendered_context, contributions) = render_context_files(&context_files);
        if let Some(rendered_context) = rendered_context {
            sections.push(rendered_context);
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
            prompt_contributions: contributions,
            ..BeforeAgentStartPatch::default()
        })
    }

    async fn tool_call(
        &self,
        context: AgentPluginContext,
        event: ToolCallEvent,
    ) -> Result<ToolCallPatch, PluginError> {
        if !self.config.confine_to_roots {
            return Ok(ToolCallPatch::default());
        }
        let path_mode = match event.tool_call.name.as_str() {
            "read" | "write" | "edit" | "hashline_edit" => PathArgRequirement::Required,
            "grep" | "find" | "ls" => PathArgRequirement::OptionalDefaultCwd,
            _ => return Ok(ToolCallPatch::default()),
        };

        let explicit_spec = self
            .config
            .resolve_explicit_spec()
            .map_err(|error| PluginError::Failure(error.to_string()))?;
        let snapshot = explicit_spec
            .map(WorkspaceSnapshot::from)
            .unwrap_or_else(|| context.workspace().clone());
        let guard = WorkspacePathGuard::new(snapshot, true);

        let parsed: serde_json::Value =
            serde_json::from_str(event.validated_args.get()).unwrap_or(serde_json::Value::Null);
        let requested = match path_mode {
            PathArgRequirement::Required => parsed.get("path").and_then(serde_json::Value::as_str),
            PathArgRequirement::OptionalDefaultCwd => Some(
                parsed
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("."),
            ),
            PathArgRequirement::None => None,
        };

        if let Some(requested) = requested
            && let Err(error) = guard.check_path(requested)
        {
            return Ok(ToolCallPatch {
                arguments: None,
                block: Some(ToolCallBlock {
                    reason: error.to_string(),
                    terminate: false,
                }),
            });
        }

        Ok(ToolCallPatch::default())
    }
}

struct WorkspaceCommand {
    explicit_spec: Option<WorkspaceSpec>,
    confine_to_roots: bool,
}

#[async_trait]
impl Command for WorkspaceCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "workspace".into(),
            description: "Show active workspace directory and roots".into(),
            argument_hint: None,
        }
    }

    async fn execute(
        &self,
        context: CommandContext,
        arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        let trimmed = arguments.trim();
        if !trimmed.is_empty() && trimmed != "list" && trimmed != "status" {
            return Err(CommandError::InvalidArguments(
                "usage: /workspace [list|status] (configure persistent roots in .pi/workspace.json or ~/.pi/agent/workspace.json, or pass --add-dir / --workspace on launch)".into(),
            ));
        }
        let spec = self
            .explicit_spec
            .as_ref()
            .unwrap_or_else(|| context.workspace().spec());
        let mut lines = vec![format!("Working directory: {}", spec.cwd().display())];
        lines.push(format!(
            "Path confinement: {}",
            if self.confine_to_roots {
                "confined to workspace roots"
            } else {
                "unconfined (OS permissions)"
            }
        ));
        lines.push("Workspace roots:".into());
        for root in spec.roots() {
            let marker = if root.id == *spec.primary_root_id() {
                " (primary)"
            } else {
                ""
            };
            lines.push(format!(
                "  - {}{}: {}",
                root.name,
                marker,
                root.path.display()
            ));
        }
        context.ui.notify(NoticeLevel::Info, lines.join("\n"))?;
        Ok(CommandOutcome::Handled)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[tokio::test]
    async fn roots_are_described_per_run_without_accumulating_in_base_prompt() {
        let mut primary = pi_core::WorkspaceRoot::external("internal-app-id", "app", "/app");
        primary.ownership = pi_core::WorkspaceRootOwnership::ManagedWorktree {
            source_root: "/source-repository".into(),
        };
        let spec = pi_core::WorkspaceSpec::new(
            vec![
                primary,
                pi_core::WorkspaceRoot::external("internal-shared-id", "shared\nfiles", "/shared"),
            ],
            pi_core::WorkspaceRootId::new("internal-app-id"),
            "/app/src",
        )
        .unwrap();
        let epoch = pi_plugin::PluginContextEpoch::with_workspace(
            Arc::new(pi_plugin::UnavailablePluginContext),
            Some(spec.snapshot()),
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
                    spec.cwd(),
                    &pi_core::AbortHandle::new().1,
                    event.clone(),
                )
                .await
                .unwrap();
            let prompt = result.system_prompt.unwrap();
            assert_eq!(
                prompt,
                "base\n\nWorking directory: \"/app/src\"\nWorkspace roots:\n- \"app\": \"/app\"\n- \"shared\\nfiles\": \"/shared\"\n\nRelative paths resolve from the working directory."
            );
        }
        assert_eq!(event.system_prompt, "base");
    }
}
