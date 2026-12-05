#![forbid(unsafe_code)]
#![warn(unreachable_pub)]

//! First-party tidy presentation plugin for `pi-rs`.
//!
//! Purely semantic and frontend-agnostic (zero Ratatui or terminal code): registers an outer
//! [`pi_plugin::ToolPresenter`] and [`pi_plugin::MessagePresenter`] middleware that transforms
//! tool and custom-message cards into transparent rounded (`╭─╮╰─╯`) or rail (`│`) frames with
//! status-aware theme slots, syntax-highlighted shell commands, tighter collapsed preview budgets,
//! Markdown read previews, and a `/tidy` configuration command.

mod command;
mod config;
mod presenter;

use std::sync::Arc;

use pi_core::PluginId;
use pi_plugin::{Plugin, RegisterContext};

pub use config::{TidyConfig, TidyConfigPatch, TidySettingsStore, TidyStyle};
pub use presenter::{TidyMessagePresenter, TidyToolPresenter, clean_copy_text};

/// Built-in generation-reloadable plugin delivering Pi-tidy presentation styling and `/tidy`.
#[derive(Clone, Default)]
pub struct TidyPlugin {
    config: TidyConfig,
    store: Option<Arc<dyn TidySettingsStore>>,
}

impl TidyPlugin {
    pub fn new(config: TidyConfig) -> Self {
        Self {
            config,
            store: None,
        }
    }

    pub fn with_settings_store(mut self, store: Arc<dyn TidySettingsStore>) -> Self {
        self.store = Some(store);
        self
    }
}

#[pi_plugin::plugin]
impl Plugin for TidyPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("tidy")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_tool_presenter(Arc::new(TidyToolPresenter::new(self.config.clone())));
        if self.config.frame_messages {
            context.register_message_presenter(Arc::new(TidyMessagePresenter::new(
                self.config.clone(),
            )));
        }
        context.register_command(Arc::new(command::TidyCommand::new(
            self.config.clone(),
            self.store.clone(),
        )))?;
        Ok(())
    }
}
