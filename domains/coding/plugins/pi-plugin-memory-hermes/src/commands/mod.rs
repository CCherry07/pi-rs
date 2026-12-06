//! Thin slash-command adapters over Hermes deep domain modules.

mod memory;
mod refine;
mod skills;

use std::sync::Arc;

use pi_plugin::{CommandContext, CommandError, NoticeLevel, RegisterContext};

use crate::config::{HermesMemoryConfig, char_len, char_prefix};
use crate::core_memory::CoreMemoryStore;
use crate::index::SearchIndex;
use crate::providers::MemoryCoordinator;
use crate::review::{ReviewScheduler, execution::HermesRuns};
use crate::skills::SkillLibraryStore;

pub(crate) struct CommandServices {
    pub(crate) core_memory: Arc<CoreMemoryStore>,
    pub(crate) index: Arc<SearchIndex>,
    pub(crate) skills: Arc<SkillLibraryStore>,
    pub(crate) coordinator: Arc<MemoryCoordinator>,
    pub(crate) runs: Arc<HermesRuns>,
    pub(crate) config: HermesMemoryConfig,
    pub(crate) review: Arc<ReviewScheduler>,
}

pub(crate) fn register(
    context: &mut RegisterContext<'_>,
    services: CommandServices,
) -> pi_plugin::Result<()> {
    memory::register(
        context,
        services.core_memory,
        services.index,
        services.coordinator,
        Arc::clone(&services.runs),
    )?;
    refine::register(context, services.runs, services.config, services.review)?;
    skills::register(context, services.skills)?;
    Ok(())
}

pub(super) fn preview(value: &str, limit: usize) -> String {
    if char_len(value) <= limit {
        value.to_string()
    } else {
        format!("{}...", char_prefix(value, limit))
    }
}

pub(super) fn notify(
    context: &CommandContext,
    message: impl Into<String>,
) -> Result<(), CommandError> {
    notify_level(context, NoticeLevel::Info, message)
}

pub(super) fn notify_level(
    context: &CommandContext,
    level: NoticeLevel,
    message: impl Into<String>,
) -> Result<(), CommandError> {
    context.ui.notify(level, message.into())?;
    Ok(())
}

pub(super) fn execution(error: impl std::fmt::Display) -> CommandError {
    CommandError::Execution(error.to_string())
}
