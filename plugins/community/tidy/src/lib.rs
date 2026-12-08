#![warn(unreachable_pub)]

//! First-party tidy presentation plugin for `pi-rs`.
//!
//! - **Default build (`default = []`, zero Ratatui dependencies):** provides semantic configuration,
//!   `/tidy` command backed by an optional [`TidySettingsStore`], box-border copy cleaner,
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
mod store;

#[cfg(feature = "ratatui")]
pub(crate) mod tui;

use std::sync::Arc;

use pi_plugin::{Plugin, PrepareContext, PrepareResult, RegisterContext};

pub use config::{
    TidyAlign, TidyCollapseTurns, TidyConfig, TidyConfigPatch, TidyHeaderStyle, TidyMaxWidth,
    TidyMessageBorderColors, TidyStyle, TidySurfaceStyle, default_tool_colors,
};
pub use presenter::{
    TidyMessagePresenter, TidyToolPresenter, clean_copy_text, is_latex_path, is_markdown_path,
};
pub use store::{
    FileTidySettingsStore, InMemoryTidySettingsStore, TidySettingsScopeInfo, TidySettingsStore,
};

/// Built-in generation-reloadable plugin delivering Pi-tidy presentation styling and `/tidy`.
#[derive(Clone)]
pub struct TidyPlugin {
    config: TidyConfig,
    store: Option<Arc<dyn TidySettingsStore>>,
    #[cfg(feature = "ratatui")]
    pub(crate) ui_state: Arc<tui::state::TidyUiState>,
}

impl Default for TidyPlugin {
    fn default() -> Self {
        Self::new(TidyConfig::default())
    }
}

impl TidyPlugin {
    /// Creates a pure in-memory [`TidyPlugin`] with no external persistence attached.
    pub fn new(config: TidyConfig) -> Self {
        Self::with_optional_store(config, None)
    }

    /// Creates a [`TidyPlugin`] backed by an external [`TidySettingsStore`] adapter.
    pub fn with_store(config: TidyConfig, store: Arc<dyn TidySettingsStore>) -> Self {
        Self::with_optional_store(config, Some(store))
    }

    /// Loads effective tidy settings from `store` and creates a store-backed [`TidyPlugin`].
    pub fn from_store(store: Arc<dyn TidySettingsStore>) -> Result<Self, String> {
        let raw = store.get_effective()?;
        let config = TidyConfig::from_settings(raw.as_ref());
        Ok(Self::with_store(config, store))
    }

    fn with_optional_store(config: TidyConfig, store: Option<Arc<dyn TidySettingsStore>>) -> Self {
        #[cfg(feature = "ratatui")]
        let ui_state = Arc::new(tui::state::TidyUiState::new(config.clone()));
        Self {
            config,
            store,
            #[cfg(feature = "ratatui")]
            ui_state,
        }
    }

    pub fn config(&self) -> &TidyConfig {
        &self.config
    }
}

#[pi_plugin::native_plugin(factory, ratatui, id = "tidy")]
impl Plugin for TidyPlugin {
    type Options = serde_json::Value;

    fn prepare(
        context: &PrepareContext,
        options: serde_json::Value,
    ) -> PrepareResult<Option<Self>> {
        let options_overlay = options.is_object().then_some(options);
        if let Some(store) = FileTidySettingsStore::from_env(context.env()) {
            let stored = store
                .get_effective()
                .map_err(pi_plugin::PrepareError::initialization)?;
            let merged = store::merge_settings_values(stored.as_ref(), options_overlay.as_ref());
            let mut config = TidyConfig::from_settings(merged.as_ref());
            let explicit_enabled = merged
                .as_ref()
                .and_then(|value| value.get("enabled"))
                .and_then(serde_json::Value::as_bool);
            if explicit_enabled.is_none() {
                config.enabled = true;
            }
            return Ok(Some(Self::with_store(config, Arc::new(store))));
        }
        Ok(Some(Self::new(TidyConfig::from_settings(
            options_overlay.as_ref(),
        ))))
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
                Arc::new(command::TidyCommand::new(
                    Arc::clone(&self.ui_state),
                    self.store.clone(),
                )),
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
                Arc::new(command::TidyCommand::new(
                    self.config.clone(),
                    self.store.clone(),
                )),
                command::tidy_completions(),
            )?;
        }
        Ok(())
    }
}
