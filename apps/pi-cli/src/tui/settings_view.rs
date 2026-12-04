//! Interactive `/settings`, `/theme`, `/hotkeys`, and `/scoped-models` bottom-pane pickers.
//!
//! Ported from `legacy/pi/packages/coding-agent/src/modes/interactive/components/{settings-selector,theme-selector,scoped-models-selector}.ts`.

#![allow(dead_code)]

use pi_settings::{
    DefaultProjectTrust, QueueModeSetting, SettingsContext, SettingsManager, SettingsValues,
    TransportSetting, UiSettingUpdate,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettingRowKind {
    Theme,
    ThinkingLevel,
    HideThinking,
    AutoCompact,
    SteeringMode,
    FollowUpMode,
    Transport,
    ShowImages,
    AutoResizeImages,
    BlockImages,
    SkillCommands,
    DefaultProjectTrust,
    OutputPad,
}

impl SettingRowKind {
    pub(crate) const ALL: &'static [Self] = &[
        Self::Theme,
        Self::ThinkingLevel,
        Self::HideThinking,
        Self::AutoCompact,
        Self::SteeringMode,
        Self::FollowUpMode,
        Self::Transport,
        Self::ShowImages,
        Self::AutoResizeImages,
        Self::BlockImages,
        Self::SkillCommands,
        Self::DefaultProjectTrust,
        Self::OutputPad,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Theme => "Theme",
            Self::ThinkingLevel => "Thinking level",
            Self::HideThinking => "Hide thinking",
            Self::AutoCompact => "Auto-compact",
            Self::SteeringMode => "Steering mode",
            Self::FollowUpMode => "Follow-up mode",
            Self::Transport => "Transport",
            Self::ShowImages => "Show images",
            Self::AutoResizeImages => "Auto-resize images",
            Self::BlockImages => "Block images",
            Self::SkillCommands => "Skill commands",
            Self::DefaultProjectTrust => "Default project trust",
            Self::OutputPad => "Output padding",
        }
    }

    pub(crate) const fn description(self) -> &'static str {
        match self {
            Self::Theme => "Color scheme for interactive TUI (enter to pick with live preview)",
            Self::ThinkingLevel => "Reasoning depth for the active model",
            Self::HideThinking => "Collapse assistant thinking blocks to 'Thinking...'",
            Self::AutoCompact => "Automatically summarize context near the model window limit",
            Self::SteeringMode => "How queued steering messages are delivered during a turn",
            Self::FollowUpMode => "How queued follow-up messages are batched after a turn",
            Self::Transport => "Preferred streaming transport for supported providers",
            Self::ShowImages => "Render inline images in supported terminals",
            Self::AutoResizeImages => "Fit attached images within 2000x2000",
            Self::BlockImages => "Omit image blocks before provider submission",
            Self::SkillCommands => "Register /skill:<name> slash commands",
            Self::DefaultProjectTrust => "Global trust policy for unseen project folders",
            Self::OutputPad => "Horizontal padding inside transcript cards (0 or 1)",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct UiSettingsState {
    pub(crate) theme_name: String,
    pub(crate) hide_thinking_block: bool,
    pub(crate) auto_compact: bool,
    pub(crate) steering_mode: QueueModeSetting,
    pub(crate) follow_up_mode: QueueModeSetting,
    pub(crate) transport: TransportSetting,
    pub(crate) show_images: bool,
    pub(crate) auto_resize_images: bool,
    pub(crate) block_images: bool,
    pub(crate) enable_skill_commands: bool,
    pub(crate) default_project_trust: DefaultProjectTrust,
    pub(crate) output_pad: u8,
    pub(crate) enabled_models: Option<Vec<String>>,
    pub(crate) extra_themes: Vec<String>,
    pub(crate) project_trusted: bool,
}

impl Default for UiSettingsState {
    fn default() -> Self {
        let defaults = SettingsValues::default();
        Self {
            theme_name: super::theme::SYSTEM_THEME_NAME.to_string(),
            hide_thinking_block: defaults.hide_thinking_block,
            auto_compact: defaults.compaction.enabled,
            steering_mode: defaults.steering_mode,
            follow_up_mode: defaults.follow_up_mode,
            transport: defaults.transport,
            show_images: defaults.terminal.show_images,
            auto_resize_images: defaults.images.auto_resize,
            block_images: defaults.images.block_images,
            enable_skill_commands: defaults.enable_skill_commands,
            default_project_trust: defaults.default_project_trust,
            output_pad: defaults.output_pad,
            enabled_models: defaults.enabled_models,
            extra_themes: defaults.themes,
            project_trusted: false,
        }
    }
}

impl UiSettingsState {
    pub(crate) fn load(
        agent_dir: &std::path::Path,
        cwd: &std::path::Path,
        project_trusted: bool,
    ) -> Self {
        let snapshot =
            SettingsManager::new(agent_dir).load(&SettingsContext::new(cwd, project_trusted));
        let eff = snapshot.effective();
        Self {
            theme_name: eff
                .theme
                .clone()
                .unwrap_or_else(|| super::theme::SYSTEM_THEME_NAME.to_string()),
            hide_thinking_block: eff.hide_thinking_block,
            auto_compact: eff.compaction.enabled,
            steering_mode: eff.steering_mode,
            follow_up_mode: eff.follow_up_mode,
            transport: eff.transport,
            show_images: eff.terminal.show_images,
            auto_resize_images: eff.images.auto_resize,
            block_images: eff.images.block_images,
            enable_skill_commands: eff.enable_skill_commands,
            default_project_trust: snapshot.default_project_trust(),
            output_pad: eff.output_pad,
            enabled_models: eff.enabled_models.clone(),
            extra_themes: eff.themes.clone(),
            project_trusted,
        }
    }

    pub(crate) fn value_label(&self, row: SettingRowKind, current_thinking: &str) -> String {
        match row {
            SettingRowKind::Theme => self.theme_name.clone(),
            SettingRowKind::ThinkingLevel => current_thinking.to_string(),
            SettingRowKind::HideThinking => on_off(self.hide_thinking_block),
            SettingRowKind::AutoCompact => on_off(self.auto_compact),
            SettingRowKind::SteeringMode => match self.steering_mode {
                QueueModeSetting::OneAtATime => "one-at-a-time".to_string(),
                QueueModeSetting::All => "all".to_string(),
            },
            SettingRowKind::FollowUpMode => match self.follow_up_mode {
                QueueModeSetting::OneAtATime => "one-at-a-time".to_string(),
                QueueModeSetting::All => "all".to_string(),
            },
            SettingRowKind::Transport => match self.transport {
                TransportSetting::Auto => "auto".to_string(),
                TransportSetting::Sse => "sse".to_string(),
                TransportSetting::Websocket => "websocket".to_string(),
                TransportSetting::WebsocketCached => "websocket-cached".to_string(),
            },
            SettingRowKind::ShowImages => on_off(self.show_images),
            SettingRowKind::AutoResizeImages => on_off(self.auto_resize_images),
            SettingRowKind::BlockImages => on_off(self.block_images),
            SettingRowKind::SkillCommands => on_off(self.enable_skill_commands),
            SettingRowKind::DefaultProjectTrust => match self.default_project_trust {
                DefaultProjectTrust::Ask => "ask".to_string(),
                DefaultProjectTrust::Always => "always".to_string(),
                DefaultProjectTrust::Never => "never".to_string(),
            },
            SettingRowKind::OutputPad => self.output_pad.to_string(),
        }
    }

    pub(crate) fn cycle_row(&mut self, row: SettingRowKind) -> Option<UiSettingUpdate> {
        Some(match row {
            SettingRowKind::Theme | SettingRowKind::ThinkingLevel => return None,
            SettingRowKind::HideThinking => {
                self.hide_thinking_block = !self.hide_thinking_block;
                UiSettingUpdate::HideThinkingBlock(self.hide_thinking_block)
            }
            SettingRowKind::AutoCompact => {
                self.auto_compact = !self.auto_compact;
                UiSettingUpdate::AutoCompaction(self.auto_compact)
            }
            SettingRowKind::SteeringMode => {
                self.steering_mode = match self.steering_mode {
                    QueueModeSetting::OneAtATime => QueueModeSetting::All,
                    QueueModeSetting::All => QueueModeSetting::OneAtATime,
                };
                UiSettingUpdate::SteeringMode(self.steering_mode)
            }
            SettingRowKind::FollowUpMode => {
                self.follow_up_mode = match self.follow_up_mode {
                    QueueModeSetting::OneAtATime => QueueModeSetting::All,
                    QueueModeSetting::All => QueueModeSetting::OneAtATime,
                };
                UiSettingUpdate::FollowUpMode(self.follow_up_mode)
            }
            SettingRowKind::Transport => {
                self.transport = match self.transport {
                    TransportSetting::Auto => TransportSetting::Sse,
                    TransportSetting::Sse => TransportSetting::Websocket,
                    TransportSetting::Websocket => TransportSetting::WebsocketCached,
                    TransportSetting::WebsocketCached => TransportSetting::Auto,
                };
                UiSettingUpdate::Transport(self.transport)
            }
            SettingRowKind::ShowImages => {
                self.show_images = !self.show_images;
                UiSettingUpdate::ShowImages(self.show_images)
            }
            SettingRowKind::AutoResizeImages => {
                self.auto_resize_images = !self.auto_resize_images;
                UiSettingUpdate::AutoResizeImages(self.auto_resize_images)
            }
            SettingRowKind::BlockImages => {
                self.block_images = !self.block_images;
                UiSettingUpdate::BlockImages(self.block_images)
            }
            SettingRowKind::SkillCommands => {
                self.enable_skill_commands = !self.enable_skill_commands;
                UiSettingUpdate::EnableSkillCommands(self.enable_skill_commands)
            }
            SettingRowKind::DefaultProjectTrust => {
                self.default_project_trust = match self.default_project_trust {
                    DefaultProjectTrust::Ask => DefaultProjectTrust::Always,
                    DefaultProjectTrust::Always => DefaultProjectTrust::Never,
                    DefaultProjectTrust::Never => DefaultProjectTrust::Ask,
                };
                UiSettingUpdate::DefaultProjectTrust(self.default_project_trust)
            }
            SettingRowKind::OutputPad => {
                self.output_pad = if self.output_pad == 0 { 1 } else { 0 };
                UiSettingUpdate::OutputPad(self.output_pad)
            }
        })
    }
}

fn on_off(value: bool) -> String {
    if value {
        "true".to_string()
    } else {
        "false".to_string()
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ScopedModelsPicker {
    pub(crate) items: Vec<(String, String, bool)>,
}

impl ScopedModelsPicker {
    pub(crate) fn from_models(
        models: &[pi_core::ModelSpec],
        enabled_models: Option<&[String]>,
    ) -> Self {
        let items = models
            .iter()
            .map(|m| {
                let key = format!("{}/{}", m.provider, m.id);
                let checked = enabled_models.is_none_or(|enabled| {
                    enabled
                        .iter()
                        .any(|pat| pat == &key || pat == m.id.as_str())
                });
                (key, m.name.clone(), checked)
            })
            .collect();
        Self { items }
    }

    pub(crate) fn toggle(&mut self, index: usize) {
        if let Some(item) = self.items.get_mut(index) {
            item.2 = !item.2;
        }
    }

    pub(crate) fn set_all(&mut self, value: bool) {
        for item in &mut self.items {
            item.2 = value;
        }
    }

    pub(crate) fn selected_keys(&self) -> Option<Vec<String>> {
        if self.items.iter().all(|(_, _, checked)| *checked) {
            None
        } else {
            Some(
                self.items
                    .iter()
                    .filter(|(_, _, checked)| *checked)
                    .map(|(key, _, _)| key.clone())
                    .collect(),
            )
        }
    }
}
