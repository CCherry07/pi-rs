use std::borrow::Cow;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use pi_plugin::{
    Command, CommandContext, CommandError, CommandOutcome, CommandSpec, NewSessionOptions,
    NoticeLevel, SessionReplacement, UiCompletion,
};
use pi_workspace::{CodingContextExt, WorkspaceSpec, insert_workspace_metadata};

use crate::config::{
    NamedWorkspacePreset, WORKSPACES_FILE_NAME, WorkspacesDocument, compact_home_path,
    resolve_preset_spec, workspace_preset_metadata,
};

pub(crate) struct WorkspaceCommand {
    pub(crate) explicit_spec: Option<WorkspaceSpec>,
    pub(crate) confine_to_roots: bool,
    pub(crate) active_workspace_name: Option<String>,
    pub(crate) active_workspace_description: Option<String>,
    pub(crate) active_workspace_settings: Option<serde_json::Map<String, serde_json::Value>>,
    pub(crate) workspaces_file: Option<PathBuf>,
    pub(crate) configured_workspaces: Vec<NamedWorkspacePreset>,
}

impl WorkspaceCommand {
    pub(crate) fn argument_completions(&self) -> Vec<UiCompletion> {
        let mut items = vec![
            UiCompletion {
                value: "list".into(),
                label: "list".into(),
                description: Some("List active and configured workspaces".into()),
            },
            UiCompletion {
                value: "status".into(),
                label: "status".into(),
                description: Some("Show active workspace directory and roots".into()),
            },
            UiCompletion {
                value: "switch ".into(),
                label: "switch".into(),
                description: Some("Switch to a configured workspace".into()),
            },
            UiCompletion {
                value: "use ".into(),
                label: "use".into(),
                description: Some("Switch to a configured workspace".into()),
            },
        ];

        for preset in &self.configured_workspaces {
            if preset.name.chars().any(char::is_whitespace) {
                continue;
            }
            let summary = self.preset_summary(preset);
            if !matches!(preset.name.as_str(), "list" | "status" | "switch" | "use") {
                items.push(UiCompletion {
                    value: preset.name.clone(),
                    label: preset.name.clone(),
                    description: Some(summary.clone()),
                });
            }
            items.push(UiCompletion {
                value: format!("switch {}", preset.name),
                label: preset.name.clone(),
                description: Some(summary.clone()),
            });
            items.push(UiCompletion {
                value: format!("use {}", preset.name),
                label: preset.name.clone(),
                description: Some(summary),
            });
        }

        items
    }

    fn load_catalog(&self) -> Result<WorkspacesDocument, CommandError> {
        if let Some(path) = &self.workspaces_file {
            return WorkspacesDocument::load_file(path)
                .map(Option::unwrap_or_default)
                .map_err(|error| CommandError::Execution(format!("{} ({error})", path.display())));
        }
        Ok(WorkspacesDocument {
            schema: None,
            workspaces: self.configured_workspaces.clone(),
        })
    }

    fn active_spec(
        &self,
        context: &CommandContext,
    ) -> Result<Cow<'_, WorkspaceSpec>, CommandError> {
        if let Some(spec) = &self.explicit_spec {
            return Ok(Cow::Borrowed(spec));
        }
        let snapshot = context
            .require_workspace()
            .map_err(|error| CommandError::Execution(error.to_string()))?;
        Ok(Cow::Owned(snapshot.spec().clone()))
    }

    fn preset_base_dir(&self, fallback_cwd: &Path) -> PathBuf {
        self.workspaces_file
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| fallback_cwd.to_path_buf())
    }

    fn workspaces_path_hint(&self) -> String {
        self.workspaces_file
            .as_deref()
            .map(compact_home_path)
            .unwrap_or_else(|| format!("~/.pi/agent/{WORKSPACES_FILE_NAME}"))
    }

    fn is_active_preset(&self, preset: &NamedWorkspacePreset) -> bool {
        self.active_workspace_name.as_deref() == Some(preset.name.as_str())
    }

    fn preset_summary(&self, preset: &NamedWorkspacePreset) -> String {
        let mut parts = Vec::new();
        if self.is_active_preset(preset) {
            parts.push("current".to_owned());
        }
        if preset.default {
            parts.push("default".to_owned());
        }
        if let Some(description) = &preset.description {
            parts.push(description.clone());
        }
        parts.push(compact_home_path(&preset.cwd));
        if !preset.roots.is_empty() {
            let noun = if preset.roots.len() == 1 {
                "root"
            } else {
                "roots"
            };
            parts.push(format!("+{} {noun}", preset.roots.len()));
        }
        if preset.confine_to_roots {
            parts.push("confined".to_owned());
        }
        if preset
            .settings
            .as_ref()
            .is_some_and(|settings| !settings.is_empty())
        {
            parts.push("settings".to_owned());
        }
        parts.join(" · ")
    }

    fn selector_option(&self, preset: &NamedWorkspacePreset) -> String {
        let marker = if self.is_active_preset(preset) {
            "● "
        } else {
            "  "
        };
        format!("{marker}{} — {}", preset.name, self.preset_summary(preset))
    }

    fn format_status(&self, context: &CommandContext) -> Result<String, CommandError> {
        let spec = self.active_spec(context)?;
        let mut lines = Vec::new();
        if let Some(name) = &self.active_workspace_name {
            if let Some(description) = &self.active_workspace_description {
                lines.push(format!("Workspace: {name} — {description}"));
            } else {
                lines.push(format!("Workspace: {name}"));
            }
        }
        lines.push(format!("Working directory: {}", spec.cwd().display()));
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
            let description_suffix = root
                .description
                .as_deref()
                .map(|desc| format!(" — {desc}"))
                .unwrap_or_default();
            lines.push(format!(
                "  - {}{}: {}{}",
                root.name,
                marker,
                root.path.display(),
                description_suffix
            ));
        }
        Ok(lines.join("\n"))
    }

    fn format_list(
        &self,
        context: &CommandContext,
        catalog: &WorkspacesDocument,
    ) -> Result<String, CommandError> {
        let mut sections = vec![self.format_status(context)?];
        let path_hint = self.workspaces_path_hint();
        if catalog.workspaces().is_empty() {
            sections.push(format!(
                "Configured workspaces ({path_hint}): none\nAdd a JSON array of workspaces to {path_hint} to switch with /workspace."
            ));
        } else {
            let mut lines = vec![format!("Configured workspaces ({path_hint}):")];
            for preset in catalog.workspaces() {
                lines.push(format!("  {}", self.selector_option(preset)));
            }
            lines.push("Run /workspace or /workspace <name> to switch.".into());
            sections.push(lines.join("\n"));
        }
        Ok(sections.join("\n\n"))
    }

    async fn pick_and_switch(
        &self,
        context: &CommandContext,
        catalog: &WorkspacesDocument,
    ) -> Result<CommandOutcome, CommandError> {
        let options: Vec<String> = catalog
            .workspaces()
            .iter()
            .map(|preset| self.selector_option(preset))
            .collect();
        let selected = tokio::select! {
            biased;
            () = context.signal().wait() => return Err(CommandError::Aborted),
            selected = context.ui.select("Switch workspace", options) => selected?,
        };
        let Some(index) = selected else {
            return Ok(CommandOutcome::Handled);
        };
        let Some(preset) = catalog.workspaces().get(index) else {
            return Ok(CommandOutcome::Handled);
        };
        self.switch_to_preset(context, preset).await
    }

    async fn switch_to_preset(
        &self,
        context: &CommandContext,
        preset: &NamedWorkspacePreset,
    ) -> Result<CommandOutcome, CommandError> {
        if context.signal().is_aborted() {
            return Err(CommandError::Aborted);
        }
        let current_spec = self.active_spec(context)?;
        let base_dir = self.preset_base_dir(current_spec.cwd());
        let target_spec = resolve_preset_spec(preset, &base_dir)
            .map_err(|error| CommandError::Execution(error.to_string()))?;
        if self.is_active_preset(preset)
            && *current_spec == target_spec
            && self.confine_to_roots == preset.confine_to_roots
            && self
                .active_workspace_settings
                .as_ref()
                .filter(|map| !map.is_empty())
                == preset.settings.as_ref().filter(|map| !map.is_empty())
        {
            context.ui.notify(
                NoticeLevel::Info,
                format!(
                    "Already using workspace '{}' ({})",
                    preset.name,
                    target_spec.cwd().display()
                ),
            )?;
            return Ok(CommandOutcome::Handled);
        }
        let mut metadata = workspace_preset_metadata(&preset.name, preset.confine_to_roots);
        insert_workspace_metadata(&mut metadata, &target_spec)
            .map_err(|error| CommandError::Execution(error.to_string()))?;
        match context
            .session
            .create(NewSessionOptions {
                parent_session: None,
                metadata: Some(metadata),
            })
            .await?
        {
            SessionReplacement::Cancelled => {
                context
                    .ui
                    .notify(NoticeLevel::Info, "Workspace switch cancelled")?;
            }
            SessionReplacement::Replaced(replacement) => {
                let roots_summary = if target_spec.roots().len() > 1 {
                    format!(" · {} roots", target_spec.roots().len())
                } else {
                    String::new()
                };
                let confine_summary = if preset.confine_to_roots {
                    " · confined"
                } else {
                    ""
                };
                replacement.ui.notify(
                    NoticeLevel::Info,
                    format!(
                        "Switched to workspace '{}' ({}{roots_summary}{confine_summary})",
                        preset.name,
                        target_spec.cwd().display()
                    ),
                )?;
            }
        }
        Ok(CommandOutcome::Handled)
    }

    fn resolve_target_error(
        &self,
        requested: &str,
        catalog: &WorkspacesDocument,
        error: crate::WorkspaceConfigError,
    ) -> CommandError {
        if catalog.workspaces().is_empty() {
            return CommandError::InvalidArguments(format!(
                "{error}. Configure workspaces in {} or run /workspace status.",
                self.workspaces_path_hint()
            ));
        }
        let available = catalog
            .workspaces()
            .iter()
            .map(|preset| preset.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        CommandError::InvalidArguments(format!(
            "unknown workspace '{requested}' ({error}). Available workspaces: {available}. Usage: /workspace [name|list|status|switch [name]]"
        ))
    }

    async fn run(
        &self,
        context: &CommandContext,
        arguments: &str,
    ) -> Result<CommandOutcome, CommandError> {
        if context.signal().is_aborted() {
            return Err(CommandError::Aborted);
        }
        let trimmed = arguments.trim();
        if trimmed == "status" {
            context
                .ui
                .notify(NoticeLevel::Info, self.format_status(context)?)?;
            return Ok(CommandOutcome::Handled);
        }

        let catalog = self.load_catalog()?;

        if trimmed.is_empty() {
            if context.ui.is_available().unwrap_or(false) && !catalog.workspaces().is_empty() {
                return self.pick_and_switch(context, &catalog).await;
            }
            context
                .ui
                .notify(NoticeLevel::Info, self.format_list(context, &catalog)?)?;
            return Ok(CommandOutcome::Handled);
        }

        if trimmed == "list" {
            context
                .ui
                .notify(NoticeLevel::Info, self.format_list(context, &catalog)?)?;
            return Ok(CommandOutcome::Handled);
        }

        let explicit_switch_target = trimmed
            .strip_prefix("switch")
            .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
            .or_else(|| {
                trimmed
                    .strip_prefix("use")
                    .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
            });

        if let Some(rest) = explicit_switch_target {
            let target = rest.trim();
            if target.is_empty() {
                if catalog.workspaces().is_empty() {
                    return Err(CommandError::Execution(format!(
                        "no workspaces configured in {}",
                        self.workspaces_path_hint()
                    )));
                }
                if !context.ui.is_available().unwrap_or(false) {
                    return Err(CommandError::InvalidArguments(
                        "usage: /workspace switch <name>".into(),
                    ));
                }
                return self.pick_and_switch(context, &catalog).await;
            }
            let preset = catalog
                .resolve(target)
                .map_err(|error| self.resolve_target_error(target, &catalog, error))?;
            return self.switch_to_preset(context, preset).await;
        }

        let preset = catalog
            .resolve(trimmed)
            .map_err(|error| self.resolve_target_error(trimmed, &catalog, error))?;
        self.switch_to_preset(context, preset).await
    }
}

#[async_trait]
impl Command for WorkspaceCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "workspace".into(),
            description: "Inspect or switch configured workspaces".into(),
            argument_hint: Some("[name|list|status|switch [name]]".into()),
        }
    }

    async fn execute(
        &self,
        context: CommandContext,
        arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        let result = self.run(&context, &arguments).await;
        if let Err(error) = &result
            && !matches!(error, CommandError::Aborted)
        {
            let _ = context.ui.notify(NoticeLevel::Error, error.to_string());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use pi_plugin::{
        ModelsContextAccess, PluginContextEpoch, PluginContextResult, PluginContextScope,
        SessionContextAccess, UiContextAccess, UiDialogRequest, UiDialogResponse,
    };
    use pi_workspace::{
        WORKSPACE_METADATA_KEY, decode_workspace_metadata_raw, workspace_environment,
    };

    use super::*;
    use crate::WorkspacePlugin;

    struct FakeAccess {
        has_ui: bool,
        answers: Mutex<VecDeque<Option<usize>>>,
        dialogs: Mutex<Vec<UiDialogRequest>>,
        notices: Mutex<Vec<(NoticeLevel, String)>>,
        created: Mutex<Vec<NewSessionOptions>>,
        cancel_switch: bool,
        next: Option<PluginContextEpoch>,
    }

    impl FakeAccess {
        fn new(
            has_ui: bool,
            answers: Vec<Option<usize>>,
            next: Option<PluginContextEpoch>,
        ) -> Self {
            Self {
                has_ui,
                answers: Mutex::new(answers.into()),
                dialogs: Mutex::new(Vec::new()),
                notices: Mutex::new(Vec::new()),
                created: Mutex::new(Vec::new()),
                cancel_switch: false,
                next,
            }
        }
    }

    impl ModelsContextAccess for FakeAccess {}

    #[async_trait]
    impl UiContextAccess for FakeAccess {
        fn has_ui(&self) -> PluginContextResult<bool> {
            Ok(self.has_ui)
        }

        fn ui_notify(&self, level: NoticeLevel, message: String) -> PluginContextResult<()> {
            self.notices.lock().unwrap().push((level, message));
            Ok(())
        }

        async fn ui_dialog(
            &self,
            request: UiDialogRequest,
            _: Option<u64>,
        ) -> PluginContextResult<Option<UiDialogResponse>> {
            let UiDialogRequest::Select { options, .. } = &request else {
                panic!("expected select dialog");
            };
            let answer = self
                .answers
                .lock()
                .unwrap()
                .pop_front()
                .expect("expected scripted dialog answer")
                .map(|index| UiDialogResponse::Value(options[index].clone()))
                .unwrap_or(UiDialogResponse::Cancelled);
            self.dialogs.lock().unwrap().push(request);
            Ok(Some(answer))
        }
    }

    #[async_trait]
    impl SessionContextAccess for FakeAccess {
        async fn new_session(
            &self,
            scope: PluginContextScope,
            options: NewSessionOptions,
        ) -> PluginContextResult<pi_plugin::PluginContextReplacement> {
            self.created.lock().unwrap().push(options);
            if self.cancel_switch {
                return Ok(pi_plugin::PluginContextReplacement {
                    cancelled: true,
                    context: None,
                });
            }
            let next = self
                .next
                .as_ref()
                .ok_or_else(|| pi_plugin::PluginContextError::Failed("no next epoch".into()))?;
            Ok(pi_plugin::PluginContextReplacement {
                cancelled: false,
                context: Some(next.handle(scope)),
            })
        }
    }

    #[tokio::test]
    async fn workspace_command_switches_interactively_and_directly_with_completions() {
        let root = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(root.path()).unwrap();
        let agent_dir = base.join("agent");
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        let shared = base.join("shared");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();
        std::fs::create_dir_all(&shared).unwrap();

        let workspaces_file = agent_dir.join("workspaces.json");
        std::fs::write(
            &workspaces_file,
            serde_json::json!([
                {
                    "name": "alpha",
                    "primaryRoot": repo_a,
                    "default": true
                },
                {
                    "name": "beta",
                    "primaryRoot": repo_b,
                    "roots": [
                        { "name": "shared", "path": "../shared" }
                    ],
                    "confineToRoots": true,
                    "description": "Beta workspace"
                },
                {
                    "name": "Team Space",
                    "primaryRoot": repo_b
                }
            ])
            .to_string(),
        )
        .unwrap();

        let doc = WorkspacesDocument::load_file(&workspaces_file)
            .unwrap()
            .unwrap();

        let plugin = WorkspacePlugin::local(&repo_a)
            .with_command(true)
            .active_workspace_name("alpha")
            .workspaces_file(&workspaces_file)
            .configured_workspaces(doc.workspaces().to_vec());

        let (_, frozen) = pi_plugin::RegistriesBuilder::new()
            .register_plugins(vec![Arc::new(plugin)])
            .unwrap();
        let completions = frozen.command_completions();
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].name, "workspace");
        let top_values: Vec<&str> = completions[0]
            .matching("")
            .into_iter()
            .map(|item| item.value.as_str())
            .collect();
        assert!(top_values.contains(&"alpha"));
        assert!(top_values.contains(&"beta"));
        assert!(top_values.contains(&"list"));
        assert!(top_values.contains(&"switch "));
        let switch_values: Vec<&str> = completions[0]
            .matching("switch ")
            .into_iter()
            .map(|item| item.value.as_str())
            .collect();
        assert_eq!(switch_values, ["switch alpha", "switch beta"]);

        let command = frozen.command("workspace").unwrap();

        // 1. Bare /workspace in interactive UI opens selector and switches to "beta".
        let next_access = Arc::new(FakeAccess::new(true, vec![], None));
        let next_epoch = PluginContextEpoch::new(next_access.clone());
        let access = Arc::new(FakeAccess::new(true, vec![Some(1)], Some(next_epoch)));
        let epoch = PluginContextEpoch::with_env(
            access.clone(),
            workspace_environment(WorkspaceSpec::from_cwd(&repo_a).snapshot()),
        );
        let (_, signal) = pi_core::AbortHandle::new();
        let ctx = CommandContext::with_plugin_context(signal, epoch.command_context());
        command.execute(ctx, String::new()).await.unwrap();

        assert_eq!(access.dialogs.lock().unwrap().len(), 1);
        {
            let created = access.created.lock().unwrap();
            assert_eq!(created.len(), 1);
            let metadata = created[0].metadata.as_ref().unwrap();
            let raw = serde_json::value::to_raw_value(&metadata[WORKSPACE_METADATA_KEY]).unwrap();
            let switched_spec = decode_workspace_metadata_raw(&raw, None).unwrap();
            assert_eq!(switched_spec.cwd(), repo_b.as_path());
            assert_eq!(switched_spec.roots().len(), 2);
            assert_eq!(metadata["pi-rs.workspace-preset"], "beta");
            assert_eq!(metadata["pi-rs.workspace-confine"], true);
        }
        {
            let next_notices = next_access.notices.lock().unwrap();
            assert_eq!(next_notices.len(), 1);
            assert!(next_notices[0].1.contains("Switched to workspace 'beta'"));
        }

        // 2. Selecting already-active identical workspace is a no-op without session replacement.
        let noop_access = Arc::new(FakeAccess::new(true, vec![Some(0)], None));
        let noop_epoch = PluginContextEpoch::with_env(
            noop_access.clone(),
            workspace_environment(WorkspaceSpec::from_cwd(&repo_a).snapshot()),
        );
        let (_, signal) = pi_core::AbortHandle::new();
        let ctx = CommandContext::with_plugin_context(signal, noop_epoch.command_context());
        command.execute(ctx, "alpha".into()).await.unwrap();
        assert!(noop_access.created.lock().unwrap().is_empty());
        assert!(
            noop_access.notices.lock().unwrap()[0]
                .1
                .contains("Already using workspace 'alpha'")
        );

        // 3. Direct switch works for workspace names containing spaces via /workspace switch <name>.
        let space_next = Arc::new(FakeAccess::new(false, vec![], None));
        let space_next_epoch = PluginContextEpoch::new(space_next.clone());
        let space_access = Arc::new(FakeAccess::new(false, vec![], Some(space_next_epoch)));
        let space_epoch = PluginContextEpoch::with_env(
            space_access.clone(),
            workspace_environment(WorkspaceSpec::from_cwd(&repo_a).snapshot()),
        );
        let (_, signal) = pi_core::AbortHandle::new();
        let ctx = CommandContext::with_plugin_context(signal, space_epoch.command_context());
        command
            .execute(ctx, "switch Team Space".into())
            .await
            .unwrap();
        assert_eq!(
            space_access.created.lock().unwrap()[0]
                .metadata
                .as_ref()
                .unwrap()["pi-rs.workspace-preset"],
            "Team Space"
        );

        // 4. Unknown workspace returns an actionable error listing configured workspaces.
        let err_access = Arc::new(FakeAccess::new(false, vec![], None));
        let err_epoch = PluginContextEpoch::with_env(
            err_access.clone(),
            workspace_environment(WorkspaceSpec::from_cwd(&repo_a).snapshot()),
        );
        let (_, signal) = pi_core::AbortHandle::new();
        let ctx = CommandContext::with_plugin_context(signal, err_epoch.command_context());
        let err = command.execute(ctx, "nope".into()).await.unwrap_err();
        assert!(err.to_string().contains("alpha"));
        assert!(err.to_string().contains("beta"));
    }
}
