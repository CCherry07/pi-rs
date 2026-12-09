//! Thin Pi `Tool` adapters over Hermes deep domain modules.

mod external;
mod memory;
mod memory_search;
mod session_search;
mod skill;

use std::sync::Arc;

use pi_core::ToolResult;
use pi_plugin::{RegisterContext, ToolError};
use serde_json::Value;

use crate::config::{SessionSearchVariant, char_len, char_prefix};
use crate::core_memory::CoreMemoryStore;
use crate::index::SearchIndex;
use crate::model::StoreError;
use crate::providers::MemoryCoordinator;
use crate::raw_json;
use crate::review::execution::HermesRuns;
use crate::skills::SkillLibraryStore;

pub(crate) fn register(
    context: &mut RegisterContext<'_>,
    core_memory: Arc<CoreMemoryStore>,
    index: Arc<SearchIndex>,
    skills: Arc<SkillLibraryStore>,
    coordinator: Arc<MemoryCoordinator>,
    runs: Arc<HermesRuns>,
    session_search_variant: SessionSearchVariant,
) -> pi_plugin::Result<()> {
    context.register_tool(Arc::new(memory::MemoryTool::new(
        Arc::clone(&core_memory),
        Arc::clone(&index),
        Arc::clone(&runs),
    )))?;
    context.register_tool(Arc::new(memory_search::MemorySearchTool::new(Arc::clone(
        &index,
    ))))?;
    context.register_tool(Arc::new(session_search::SessionSearchTool::new(
        index,
        session_search_variant,
    )))?;
    skill::register(context, skills, runs)?;
    external::register(context, coordinator)?;
    context.register_tool_presenter(Arc::new(crate::presentation::HermesMemoryPresenter));
    Ok(())
}

pub(super) fn tool_json(text: impl Into<String>, details: Value, is_error: bool) -> ToolResult {
    ToolResult {
        structured_content: None,
        content: vec![pi_core::ContentBlock::Text(pi_core::TextContent::new(text))],
        details: Some(raw_json(&details)),
        usage: None,
        added_tool_names: None,
        is_error,
        terminate: false,
    }
}

pub(super) fn required<'a>(input: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    input
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid(format!("{key} must be a non-empty string")))
}

pub(super) fn optional_string(input: &Value, key: &str) -> Option<String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub(super) fn string_array(input: &Value, key: &str) -> Vec<String> {
    input
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

pub(super) fn number(
    input: &Value,
    key: &str,
    default: usize,
    minimum: usize,
    maximum: usize,
) -> usize {
    input
        .get(key)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .map(|value| value.floor().max(minimum as f64).min(maximum as f64) as usize)
        .unwrap_or(default)
}

pub(super) fn truncate(text: &str, limit: usize) -> (String, bool) {
    if char_len(text) <= limit {
        return (text.to_string(), false);
    }
    let prefix = char_prefix(text, limit);
    (
        format!(
            "{prefix}\n... (truncated, {} chars total — refine the query or increase snippetChars)",
            char_len(text)
        ),
        true,
    )
}

pub(super) fn cap_output(text: String, limit: usize) -> (String, bool) {
    let count = char_len(&text);
    if count <= limit {
        return (text, false);
    }
    let suffix = format!(
        "\n... (output truncated, {count} chars total — refine the query or lower the result limit)"
    );
    let keep = limit.saturating_sub(char_len(&suffix));
    (format!("{}{suffix}", char_prefix(&text, keep)), true)
}

pub(super) fn display_date(value: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|date| date.format("%b %-d, %Y").to_string())
        .unwrap_or_else(|_| value.to_string())
}

pub(crate) fn percent_encode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

pub(super) fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::InvalidArguments(message.into())
}

pub(super) fn store_error(error: StoreError) -> ToolError {
    ToolError::Execution(error.to_string())
}
