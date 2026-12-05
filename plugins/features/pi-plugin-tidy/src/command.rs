//! Interactive and subcommand `/tidy` control surface backed by [`TidySettingsStore`].

use std::sync::Arc;

use async_trait::async_trait;
use pi_plugin::{
    Command, CommandContext, CommandError, CommandOutcome, CommandSpec, NoticeLevel,
    PluginContextError, PluginContextResult, PresentationMode, UiComponent, UiComponentUpdate,
    UiInteraction, UiNode, UiNodeKind, UiOverlayOptions, UiRegion, UiRegionPlacement, UiShortcut,
    UiSurfaceEvent, UiSurfaceFrame, UiTone,
};

use crate::config::{TidyConfig, TidyConfigPatch, TidySettingsStore, TidyStyle};

#[derive(Clone)]
pub(crate) struct TidyCommand {
    config: TidyConfig,
    store: Option<Arc<dyn TidySettingsStore>>,
}

impl TidyCommand {
    pub(crate) fn new(config: TidyConfig, store: Option<Arc<dyn TidySettingsStore>>) -> Self {
        Self { config, store }
    }
}

#[async_trait]
impl Command for TidyCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "tidy".into(),
            description: "Configure tidy frames, tool-group folding, and bash highlighting".into(),
            argument_hint: Some(
                "[settings|status|on|off|style rounded|rail|group on|off|icons on|off|bash on|off|messages on|off|copy on|off]"
                    .into(),
            ),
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

impl TidyCommand {
    async fn run(
        &self,
        context: &CommandContext,
        arguments: &str,
    ) -> Result<CommandOutcome, CommandError> {
        if context.signal().is_aborted() {
            return Err(CommandError::Aborted);
        }
        let tokens: Vec<&str> = arguments.split_whitespace().collect();
        match tokens.as_slice() {
            [] | ["status"] => {
                context
                    .ui
                    .notify(NoticeLevel::Info, format_status(&self.config))?;
                Ok(CommandOutcome::Handled)
            }
            ["settings"] => self.open_interactive_settings(context).await,
            ["on"] => self.set_enabled(context, true).await,
            ["off"] => self.set_enabled(context, false).await,
            ["style", value] => {
                let style = TidyStyle::parse(value).ok_or_else(|| {
                    CommandError::InvalidArguments("usage: /tidy style <rounded|rail>".into())
                })?;
                self.apply_patch(
                    context,
                    TidyConfigPatch {
                        style: Some(style),
                        ..Default::default()
                    },
                )
                .await
            }
            ["group", value] => {
                let enabled = parse_toggle(value, "usage: /tidy group <on|off>")?;
                self.apply_patch(
                    context,
                    TidyConfigPatch {
                        group_tools: Some(enabled),
                        ..Default::default()
                    },
                )
                .await
            }
            ["icons", value] => {
                let enabled = parse_toggle(value, "usage: /tidy icons <on|off>")?;
                self.apply_patch(
                    context,
                    TidyConfigPatch {
                        icons: Some(enabled),
                        ..Default::default()
                    },
                )
                .await
            }
            ["bash", value] => {
                let enabled = parse_toggle(value, "usage: /tidy bash <on|off>")?;
                self.apply_patch(
                    context,
                    TidyConfigPatch {
                        highlight_bash: Some(enabled),
                        ..Default::default()
                    },
                )
                .await
            }
            ["messages", value] => {
                let enabled = parse_toggle(value, "usage: /tidy messages <on|off>")?;
                self.apply_patch(
                    context,
                    TidyConfigPatch {
                        frame_messages: Some(enabled),
                        ..Default::default()
                    },
                )
                .await
            }
            ["copy", value] => {
                let enabled = parse_toggle(value, "usage: /tidy copy <on|off>")?;
                self.apply_patch(
                    context,
                    TidyConfigPatch {
                        clean_copy: Some(enabled),
                        ..Default::default()
                    },
                )
                .await
            }
            _ => Err(CommandError::InvalidArguments(
                "usage: /tidy [settings|status|on|off|style rounded|rail|group on|off|icons on|off|bash on|off|messages on|off|copy on|off]"
                    .into(),
            )),
        }
    }

    async fn open_interactive_settings(
        &self,
        context: &CommandContext,
    ) -> Result<CommandOutcome, CommandError> {
        if context.ui.mode()? != PresentationMode::Tui || !context.ui.is_available()? {
            return Err(CommandError::Execution(
                "/tidy settings requires an interactive TUI; use /tidy style|group|icons|bash|messages|copy or edit settings.json"
                    .into(),
            ));
        }
        let editor = TidySettingsEditor::new(&self.config);
        let Some(patch) = context.ui.custom(editor, context.signal().clone()).await? else {
            return Ok(CommandOutcome::Handled);
        };
        if patch.is_empty() {
            context
                .ui
                .notify(NoticeLevel::Info, "Tidy settings unchanged")?;
            return Ok(CommandOutcome::Handled);
        }
        self.apply_patch(context, patch).await
    }

    async fn set_enabled(
        &self,
        context: &CommandContext,
        enabled: bool,
    ) -> Result<CommandOutcome, CommandError> {
        let store = self.require_store()?;
        context.session.id()?;
        let path = tokio::task::spawn_blocking(move || store.set_enabled(enabled))
            .await
            .map_err(|error| {
                CommandError::Execution(format!("Tidy settings task failed: {error}"))
            })?
            .map_err(CommandError::Execution)?;
        if context.signal().is_aborted() {
            return Err(CommandError::Execution(format!(
                "Tidy feature saved to {path}, but reload was cancelled; run /reload to apply"
            )));
        }
        let replacement = context.session.reload().await.map_err(|error| {
            CommandError::Execution(format!(
                "Tidy feature saved to {path}, but reload failed: {error}"
            ))
        })?;
        replacement.ui.notify(
            NoticeLevel::Info,
            format!(
                "Tidy {} (saved to {path} and reloaded)",
                if enabled { "enabled" } else { "disabled" }
            ),
        )?;
        Ok(CommandOutcome::Handled)
    }

    async fn apply_patch(
        &self,
        context: &CommandContext,
        patch: TidyConfigPatch,
    ) -> Result<CommandOutcome, CommandError> {
        let store = self.require_store()?;
        context.session.id()?;
        let path = tokio::task::spawn_blocking(move || store.patch_config(patch))
            .await
            .map_err(|error| {
                CommandError::Execution(format!("Tidy settings task failed: {error}"))
            })?
            .map_err(CommandError::Execution)?;
        if context.signal().is_aborted() {
            return Err(CommandError::Execution(format!(
                "Tidy settings saved to {path}, but reload was cancelled; run /reload to apply"
            )));
        }
        let replacement = context.session.reload().await.map_err(|error| {
            CommandError::Execution(format!(
                "Tidy settings saved to {path}, but reload failed: {error}"
            ))
        })?;
        replacement.ui.notify(
            NoticeLevel::Info,
            format!("Tidy settings saved to {path} and reloaded"),
        )?;
        Ok(CommandOutcome::Handled)
    }

    fn require_store(&self) -> Result<Arc<dyn TidySettingsStore>, CommandError> {
        self.store.clone().ok_or_else(|| {
            CommandError::Execution(
                "Tidy settings persistence is unavailable in this host; configure TidyPlugin with a TidySettingsStore"
                    .into(),
            )
        })
    }
}

fn parse_toggle(value: &str, usage: &str) -> Result<bool, CommandError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Ok(true),
        "off" | "false" | "0" | "no" => Ok(false),
        _ => Err(CommandError::InvalidArguments(usage.into())),
    }
}

fn format_status(config: &TidyConfig) -> String {
    let flag = |b: bool| if b { "on" } else { "off" };
    format!(
        "Tidy active — style={} | groupTools={} | icons={} | highlightBash={} (lines={}) | writePreviewLines={} | renderMarkdownRead={} | showDuration={} | frameMessages={} | cleanCopy={}",
        config.style.as_str(),
        flag(config.group_tools),
        flag(config.icons),
        flag(config.highlight_bash),
        config.bash_result_lines,
        config.write_preview_lines,
        flag(config.render_markdown_read),
        flag(config.show_duration),
        flag(config.frame_messages),
        flag(config.clean_copy),
    )
}

struct TidySettingsEditor {
    initial_style: TidyStyle,
    style: TidyStyle,
    initial_flags: [bool; 7],
    flags: [bool; 7],
    focused: usize,
}

const FLAG_LABELS: [&str; 7] = [
    "Group consecutive tool calls into a clickable line",
    "Status icons on tool cards",
    "Syntax-highlight bash / powershell commands",
    "Render expanded Markdown read results",
    "Show tool duration in frame header",
    "Apply tidy frames to messages & summaries",
    "Strip box borders when copying selected text",
];

impl TidySettingsEditor {
    fn new(config: &TidyConfig) -> Self {
        let flags = [
            config.group_tools,
            config.icons,
            config.highlight_bash,
            config.render_markdown_read,
            config.show_duration,
            config.frame_messages,
            config.clean_copy,
        ];
        Self {
            initial_style: config.style,
            style: config.style,
            initial_flags: flags,
            flags,
            focused: 0,
        }
    }

    fn patch(&self) -> TidyConfigPatch {
        let changed =
            |idx: usize| (self.flags[idx] != self.initial_flags[idx]).then_some(self.flags[idx]);
        TidyConfigPatch {
            style: (self.style != self.initial_style).then_some(self.style),
            group_tools: changed(0),
            icons: changed(1),
            highlight_bash: changed(2),
            render_markdown_read: changed(3),
            show_duration: changed(4),
            frame_messages: changed(5),
            clean_copy: changed(6),
            bash_result_lines: None,
            write_preview_lines: None,
        }
    }
}

impl UiComponent for TidySettingsEditor {
    type Output = TidyConfigPatch;

    fn render(&mut self) -> PluginContextResult<UiSurfaceFrame> {
        let mut options = Vec::with_capacity(FLAG_LABELS.len() + 1);
        options.push(format!("Frame style: {}", self.style.as_str()));
        for (idx, label) in FLAG_LABELS.iter().enumerate() {
            options.push(format!(
                "[{}] {label}",
                if self.flags[idx] { "x" } else { " " }
            ));
        }
        Ok(UiSurfaceFrame {
            shortcuts: vec![UiShortcut {
                key: "space".into(),
            }],
            regions: vec![UiRegion {
                id: "tidy-dialog".into(),
                placement: UiRegionPlacement::Overlay,
                overlay: Some(UiOverlayOptions {
                    width: Some(74),
                    ..Default::default()
                }),
                root: UiNode::new(
                    "tidy-panel",
                    UiNodeKind::Panel {
                        title: "Tidy presentation settings".into(),
                        child: Box::new(UiNode::new(
                            "tidy-body",
                            UiNodeKind::Column {
                                gap: 1,
                                children: vec![
                                    UiNode::new(
                                        "tidy-options",
                                        UiNodeKind::Select {
                                            options,
                                            initial_selected: self.focused,
                                        },
                                    ),
                                    UiNode::new(
                                        "tidy-help",
                                        UiNodeKind::Text {
                                            text: "↑↓ move · Space toggle/cycle · Enter save & reload · Esc cancel".into(),
                                            tone: UiTone::Muted,
                                        },
                                    ),
                                ],
                            },
                        )),
                    },
                ),
            }],
            ..Default::default()
        })
    }

    fn handle_event(
        &mut self,
        event: UiSurfaceEvent,
    ) -> PluginContextResult<UiComponentUpdate<Self::Output>> {
        let total = FLAG_LABELS.len() + 1;
        match event {
            UiSurfaceEvent::Interaction {
                event: UiInteraction::Cancel,
                ..
            } => Ok(UiComponentUpdate::Cancel),
            UiSurfaceEvent::Interaction {
                node_id,
                event: UiInteraction::Change { value },
                ..
            } if node_id == "tidy-options" => {
                let index = serde_json::from_str::<u64>(value.get())
                    .ok()
                    .and_then(|index| usize::try_from(index).ok())
                    .filter(|index| *index < total)
                    .ok_or_else(|| {
                        PluginContextError::Failed("Invalid tidy option selection".into())
                    })?;
                self.focused = index;
                Ok(UiComponentUpdate::Continue(Vec::new()))
            }
            UiSurfaceEvent::Interaction {
                event: UiInteraction::Shortcut { key },
                ..
            } if key == "space" => {
                if self.focused == 0 {
                    self.style = match self.style {
                        TidyStyle::Rounded => TidyStyle::Rail,
                        TidyStyle::Rail => TidyStyle::Rounded,
                    };
                } else if let Some(slot) = self.flags.get_mut(self.focused - 1) {
                    *slot = !*slot;
                }
                Ok(UiComponentUpdate::Continue(Vec::new()))
            }
            UiSurfaceEvent::Interaction {
                node_id,
                event: UiInteraction::Submit { .. },
                ..
            } if node_id == "tidy-options" => Ok(UiComponentUpdate::Complete(self.patch())),
            _ => Ok(UiComponentUpdate::Continue(Vec::new())),
        }
    }
}
