#![forbid(unsafe_code)]
#![warn(unreachable_pub)]

//! First-party tidy presentation plugin for `pi-rs`.
//!
//! - **Default build (`default = []`, zero Ratatui dependencies):** provides semantic configuration,
//!   `/tidy` command backed by [`pi_plugin::PluginSettingsStore`], box-border copy cleaner,
//!   bash highlighter, diff context trimmer, Nerd Font icons, and headless `Presentation` IR
//!   presenters.
//! - **TUI build (`features = ["ratatui"]`):** implements [`pi_plugin::ratatui::TuiPlugin`],
//!   registering `TidyTranscriptMiddleware` (whole-turn folding, `"pi-tidy:turn"` session
//!   persistence, 3-level tool & thinking groups, error dedupe, anchored delegate notices,
//!   final-reply/user/shell/summary/skill framing), `TidyToolWidgetRenderer`,
//!   `TidyMessageWidgetRenderer`, `TidyMarkdownMiddleware` (hex swatches, LaTeX environments,
//!   code-block rules & copy chips, blockquote copy chips), `TidyCopyFilter`, and the live-preview
//!   `/tidy settings` Ratatui overlay — with zero tidy code inside `apps/pi-cli`.

pub mod bash_highlight;
pub mod clean_copy;
pub mod colors;
mod command;
mod config;
pub mod diff_context;
pub mod extension_notice;
pub mod icons;
mod icons_data;
pub mod nested_calls;
mod presenter;

#[cfg(feature = "ratatui")]
pub(crate) mod tui;

use std::sync::Arc;

use pi_core::PluginId;
use pi_plugin::{Plugin, PrepareContext, PrepareError, PrepareResult, RegisterContext};

pub use config::{
    TidyAlign, TidyCollapseTurns, TidyConfig, TidyConfigPatch, TidyHeaderStyle, TidyMaxWidth,
    TidyMessageBorderColors, TidyStyle, TidySurfaceStyle, default_tool_colors,
};
pub use presenter::{
    TidyMessagePresenter, TidyToolPresenter, clean_copy_text, is_latex_path, is_markdown_path,
};

/// Built-in generation-reloadable plugin delivering Pi-tidy presentation styling and `/tidy`.
#[derive(Clone)]
pub struct TidyPlugin {
    config: TidyConfig,
    #[cfg(feature = "ratatui")]
    pub(crate) ui_state: Arc<tui::state::TidyUiState>,
}

impl Default for TidyPlugin {
    fn default() -> Self {
        Self::new(TidyConfig::default())
    }
}

impl TidyPlugin {
    pub fn new(config: TidyConfig) -> Self {
        #[cfg(feature = "ratatui")]
        let ui_state = Arc::new(tui::state::TidyUiState::new(config.clone()));
        Self {
            config,
            #[cfg(feature = "ratatui")]
            ui_state,
        }
    }

    pub fn config(&self) -> &TidyConfig {
        &self.config
    }
}

#[pi_plugin::plugin]
impl Plugin for TidyPlugin {
    type Options = ();

    fn prepare(context: &PrepareContext, _options: ()) -> PrepareResult<Option<Self>> {
        let raw = context
            .settings()
            .get_namespace("tidy")
            .map_err(|error| PrepareError::initialization(error.to_string()))?;
        let config = TidyConfig::from_settings(raw.as_ref());
        Ok(Some(Self::new(config)))
    }

    fn id(&self) -> PluginId {
        PluginId::new("tidy")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        #[cfg(feature = "ratatui")]
        {
            context.register_tool_presenter(Arc::new(
                TidyToolPresenter::new(self.config.clone())
                    .with_ui_state(Arc::clone(&self.ui_state)),
            ));
            context.register_message_presenter(Arc::new(
                TidyMessagePresenter::new(self.config.clone())
                    .with_ui_state(Arc::clone(&self.ui_state)),
            ));
            context.register_command_with_completions(
                Arc::new(command::TidyCommand::new(Arc::clone(&self.ui_state))),
                command::tidy_completions(),
            )?;
        }
        #[cfg(not(feature = "ratatui"))]
        {
            if self.config.enabled {
                context
                    .register_tool_presenter(Arc::new(TidyToolPresenter::new(self.config.clone())));
                if self.config.frame_messages {
                    context.register_message_presenter(Arc::new(TidyMessagePresenter::new(
                        self.config.clone(),
                    )));
                }
            }
            context.register_command_with_completions(
                Arc::new(command::TidyCommand::new(self.config.clone())),
                command::tidy_completions(),
            )?;
        }
        Ok(())
    }
}
