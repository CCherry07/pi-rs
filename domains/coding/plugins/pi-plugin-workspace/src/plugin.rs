use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;

use pi_plugin::{
    AgentPluginContext, BeforeAgentStartEvent, BeforeAgentStartPatch, CoreError, Plugin,
    PluginError, PluginId, RegisterContext, ToolCallEvent, ToolCallPatch,
};
use pi_plugin_bash::{BashPresenter, BashTool};
use pi_plugin_edit::{EditPresenter, EditTool};
use pi_plugin_find::{FindPresenter, FindTool};
use pi_plugin_grep::{GrepPresenter, GrepTool};
use pi_plugin_ls::{LsPresenter, LsTool};
use pi_plugin_read::{ReadPresenter, ReadTool};
use pi_plugin_write::{WritePresenter, WriteTool};
use pi_workspace::{CodingContextExt, WorkspaceSnapshot, WorkspaceSpec};

use crate::command::WorkspaceCommand;
use crate::config::{
    NamedWorkspacePreset, WorkspaceAccessMode, WorkspaceConfig, WorkspaceContextFile,
    WorkspaceRootEntry,
};
use crate::confinement::check_tool_call_confinement;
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
            context_files.extend(discover_workspace_context_files(&active_spec));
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
        check_tool_call_confinement(&self.config, &context, &event)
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
                "base\n\nWorking directory: \"/app/src\"\nWorkspace roots:\n- \"app\": \"/app\"\n- \"shared\\nfiles\": \"/shared\"\n\nRelative paths resolve from the working directory."
            );
        }
        assert_eq!(event.system_prompt, "base");
    }
}
