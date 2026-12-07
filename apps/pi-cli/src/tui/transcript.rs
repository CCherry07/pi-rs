//! Semantic transcript model, history replay projection, and tool/context formatting helpers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use pi_core::{ContentBlock, Message, StopReason, ToolCallId};
use pi_session::SessionEntry;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::modes::assistant_text;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ToolState {
    Pending,
    Running,
    Succeeded,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShellState {
    Running,
    Finished {
        exit_code: Option<i32>,
        cancelled: bool,
        timed_out: bool,
        truncated: bool,
    },
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui) enum AssistantSegment {
    Thinking(String),
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui) enum TranscriptItem {
    User(String),
    Notice(String),
    Custom {
        entry: serde_json::Value,
        fallback: String,
        message: bool,
    },
    Assistant {
        text: String,
        thinking: String,
        segments: Vec<AssistantSegment>,
        streaming: bool,
        error: Option<String>,
    },
    Tool {
        id: ToolCallId,
        name: String,
        detail: Option<String>,
        input: Option<String>,
        output: Option<String>,
        render_result: Option<serde_json::Value>,
        state: ToolState,
    },
    Shell {
        command: String,
        output: String,
        excluded_from_context: bool,
        state: ShellState,
    },
    CompactionSummary {
        tokens_before: u64,
        summary: String,
    },
    BranchSummary {
        summary: String,
    },
    SkillInvocation {
        name: String,
        content: String,
    },
}

/// Auxiliary per-item metadata tracked alongside `App::transcript` for transcript middleware,
/// timestamps, skill prompt adoption, and error deduplication without altering `TranscriptItem` variants.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub(in crate::tui) struct TranscriptItemMeta {
    pub(in crate::tui) timestamp_ms: Option<i64>,
    pub(in crate::tui) provider: Option<String>,
    pub(in crate::tui) model: Option<String>,
    pub(in crate::tui) duration_ms: Option<u64>,
    pub(in crate::tui) output_tokens: Option<u64>,
    pub(in crate::tui) stop_reason: Option<String>,
    pub(in crate::tui) has_tool_calls: bool,
    pub(in crate::tui) is_error: bool,
    pub(in crate::tui) skill_has_trailing_user: bool,
    pub(in crate::tui) message_key: Option<String>,
}

pub(in crate::tui) fn stop_reason_key(reason: StopReason) -> &'static str {
    match reason {
        StopReason::Pending => "pending",
        StopReason::Stop => "stop",
        StopReason::Length => "length",
        StopReason::ToolUse => "toolUse",
        StopReason::Error => "error",
        StopReason::Aborted => "aborted",
        StopReason::Deferred => "deferred",
    }
}

pub(in crate::tui) fn assistant_meta(assistant: &pi_core::AssistantMessage) -> TranscriptItemMeta {
    let ts = (assistant.timestamp_ms > 0).then_some(assistant.timestamp_ms);
    let provider =
        (!assistant.provider.as_str().is_empty()).then(|| assistant.provider.as_str().to_string());
    let model =
        (!assistant.model.as_str().is_empty()).then(|| assistant.model.as_str().to_string());
    let output_tokens = (assistant.usage.output > 0).then_some(assistant.usage.output);
    let stop_reason = Some(stop_reason_key(assistant.stop_reason).to_string());
    let has_tool_calls = !assistant.tool_calls().is_empty();
    let is_error = matches!(
        assistant.stop_reason,
        StopReason::Error | StopReason::Length
    );
    let message_key = ts.map(|t| {
        format!(
            "a:{t}:{}:{}",
            provider.as_deref().unwrap_or(""),
            model.as_deref().unwrap_or("")
        )
    });
    TranscriptItemMeta {
        timestamp_ms: ts,
        provider,
        model,
        duration_ms: assistant.duration_ms,
        output_tokens,
        stop_reason,
        has_tool_calls,
        is_error,
        skill_has_trailing_user: false,
        message_key,
    }
}

pub(in crate::tui) fn push_history_record_with_meta(
    transcript: &mut Vec<TranscriptItem>,
    meta: &mut HashMap<usize, TranscriptItemMeta>,
    record: &pi_session::SessionRecord,
) {
    let start_len = transcript.len();
    push_history_record(transcript, record);
    let record_ts = (record.timestamp_ms > 0).then_some(record.timestamp_ms);
    match record.entry.as_ref() {
        SessionEntry::Message(msg_entry) => {
            if let Some(standard) = msg_entry.message.as_standard() {
                match standard {
                    Message::User(user) => {
                        let ts = (user.timestamp_ms > 0)
                            .then_some(user.timestamp_ms)
                            .or(record_ts);
                        let pushed = transcript.len().saturating_sub(start_len);
                        if pushed >= 1
                            && matches!(
                                transcript[start_len],
                                TranscriptItem::SkillInvocation { .. }
                            )
                        {
                            meta.insert(
                                start_len,
                                TranscriptItemMeta {
                                    timestamp_ms: ts,
                                    skill_has_trailing_user: pushed >= 2
                                        && matches!(
                                            transcript.get(start_len + 1),
                                            Some(TranscriptItem::User(_))
                                        ),
                                    ..Default::default()
                                },
                            );
                        } else if pushed >= 1 {
                            meta.insert(
                                start_len,
                                TranscriptItemMeta {
                                    timestamp_ms: ts,
                                    ..Default::default()
                                },
                            );
                        }
                    }
                    Message::Assistant(assistant)
                        if start_len < transcript.len()
                            && matches!(
                                transcript[start_len],
                                TranscriptItem::Assistant { .. }
                            ) =>
                    {
                        let mut item_meta = assistant_meta(assistant);
                        if item_meta.timestamp_ms.is_none() {
                            item_meta.timestamp_ms = record_ts;
                        }
                        meta.insert(start_len, item_meta);
                    }
                    _ => {}
                }
            }
        }
        SessionEntry::CustomMessage(_)
        | SessionEntry::Compaction(_)
        | SessionEntry::BranchSummary(_)
            if start_len < transcript.len() =>
        {
            meta.insert(
                start_len,
                TranscriptItemMeta {
                    timestamp_ms: record_ts,
                    ..Default::default()
                },
            );
        }
        _ => {}
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ToolEditPreviewEntry {
    pub(crate) args_key: String,
    pub(crate) preview: Option<Result<String, String>>,
}

#[derive(Clone, Debug)]
pub(in crate::tui) struct EditPreviewJob {
    pub(in crate::tui) epoch: u64,
    pub(in crate::tui) tool_call_id: ToolCallId,
    pub(in crate::tui) tool_name: String,
    pub(in crate::tui) cwd: PathBuf,
    pub(in crate::tui) args: serde_json::Value,
    pub(in crate::tui) args_key: String,
}

pub(in crate::tui) struct EditPreviewDone {
    pub(in crate::tui) epoch: u64,
    pub(in crate::tui) tool_call_id: ToolCallId,
    pub(in crate::tui) args_key: String,
    pub(in crate::tui) preview: Option<Result<String, String>>,
}

pub(in crate::tui) fn compute_tool_edit_preview(
    tool_name: &str,
    cwd: &Path,
    args: &serde_json::Value,
) -> Option<Result<String, String>> {
    match tool_name {
        "edit" => pi_plugin_edit::compute_edit_preview(cwd, args).map(|res| res.map(|p| p.diff)),
        "hashline_edit" => pi_plugin_hashline_edit::compute_hashline_edit_preview(cwd, args)
            .map(|res| res.map(|p| p.diff)),
        _ => None,
    }
}

pub(in crate::tui) fn user_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(in crate::tui) fn custom_content_text(content: &pi_core::CustomMessageContent) -> String {
    match content {
        pi_core::CustomMessageContent::Text(text) => text.clone(),
        pi_core::CustomMessageContent::Blocks(blocks) => user_text(blocks),
    }
}

pub(in crate::tui) fn thinking_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Thinking(block) => Some(block.thinking.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Extract ordered `Thinking` / `Text` segments from an assistant message's content blocks,
/// merging adjacent thinking runs with `"\n\n"` identically to `legacy/pi` `assistant-message.ts`.
pub(in crate::tui) fn assistant_segments(content: &[ContentBlock]) -> Vec<AssistantSegment> {
    let mut segments: Vec<AssistantSegment> = Vec::new();
    for block in content {
        match block {
            ContentBlock::Thinking(thinking) => {
                let trimmed = thinking.thinking.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(AssistantSegment::Thinking(existing)) = segments.last_mut() {
                    existing.push_str("\n\n");
                    existing.push_str(trimmed);
                } else {
                    segments.push(AssistantSegment::Thinking(trimmed.to_string()));
                }
            }
            ContentBlock::Text(text) => {
                let trimmed = text.text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(AssistantSegment::Text(existing)) = segments.last_mut() {
                    existing.push_str("\n\n");
                    existing.push_str(trimmed);
                } else {
                    segments.push(AssistantSegment::Text(trimmed.to_string()));
                }
            }
            _ => {}
        }
    }
    segments
}

pub(in crate::tui) fn push_history_entry(
    transcript: &mut Vec<TranscriptItem>,
    entry: &SessionEntry,
) {
    match entry {
        SessionEntry::Message(message) => push_history_message(transcript, &message.message),
        SessionEntry::CustomMessage(message) if message.display => {
            transcript.push(TranscriptItem::Custom {
                entry: serde_json::to_value(message).unwrap_or_default(),
                message: true,
                fallback: format!(
                    "[{}]\n{}",
                    message.custom_type,
                    custom_content_text(&message.content)
                ),
            });
        }
        SessionEntry::Compaction(compaction) => {
            transcript.push(TranscriptItem::CompactionSummary {
                tokens_before: compaction.tokens_before,
                summary: compaction.summary.clone(),
            });
        }
        SessionEntry::BranchSummary(branch) => {
            transcript.push(TranscriptItem::BranchSummary {
                summary: branch.summary.clone(),
            });
        }
        SessionEntry::Custom(entry) => transcript.push(TranscriptItem::Custom {
            entry: serde_json::to_value(entry).unwrap_or_default(),
            message: false,
            fallback: String::new(),
        }),
        _ => {}
    }
}

pub(in crate::tui) fn push_history_record(
    transcript: &mut Vec<TranscriptItem>,
    record: &pi_session::SessionRecord,
) {
    push_history_entry(transcript, record.entry.as_ref());
    if let SessionEntry::CustomMessage(message) = record.entry.as_ref()
        && message.display
        && let Some(TranscriptItem::Custom {
            entry,
            message: true,
            ..
        }) = transcript.last_mut()
    {
        let message = message.to_message(record.timestamp_ms);
        *entry = serde_json::to_value(message).unwrap_or_default();
    }
    if matches!(record.entry.as_ref(), SessionEntry::Custom(_))
        && let Some(TranscriptItem::Custom {
            entry,
            message: false,
            ..
        }) = transcript.last_mut()
    {
        *entry = serde_json::to_value(record).unwrap_or_default();
    }
}

pub(in crate::tui) fn parse_skill_block(text: &str) -> Option<(String, String, Option<String>)> {
    let rest = text.strip_prefix("<skill name=\"")?;
    let (name, rest) = rest.split_once("\" location=\"")?;
    if name.is_empty() || name.contains(['"', '\n']) {
        return None;
    }
    let (location, rest) = rest.split_once("\">\n")?;
    if location.is_empty() || location.contains(['"', '\n']) {
        return None;
    }
    let (content, after) = rest.split_once("\n</skill>")?;
    let user_message = if after.is_empty() {
        None
    } else {
        let trailing = after.strip_prefix("\n\n")?.trim();
        (!trailing.is_empty()).then(|| trailing.to_string())
    };
    Some((name.to_string(), content.to_string(), user_message))
}

pub(in crate::tui) fn push_history_message(
    transcript: &mut Vec<TranscriptItem>,
    message: &pi_session::AgentMessage,
) {
    if let Some(standard) = message.as_standard() {
        match standard {
            Message::System(_) => {}
            Message::User(user) => {
                let raw_text = user_text(&user.content);
                if message.display_text().is_some()
                    && let Some((name, content, user_message)) = parse_skill_block(&raw_text)
                {
                    transcript.push(TranscriptItem::SkillInvocation { name, content });
                    if let Some(msg) = user_message {
                        transcript.push(TranscriptItem::User(msg));
                    }
                } else {
                    let display = message.display_text().map_or(raw_text, str::to_string);
                    transcript.push(TranscriptItem::User(display));
                }
            }
            Message::Assistant(assistant) => {
                let text = assistant_text(standard).unwrap_or_default();
                let thinking = thinking_text(&assistant.content);
                let segments = assistant_segments(&assistant.content);
                let error = assistant_error(assistant);
                if !text.trim().is_empty() || !thinking.is_empty() || error.is_some() {
                    transcript.push(TranscriptItem::Assistant {
                        thinking,
                        text,
                        segments,
                        streaming: false,
                        error,
                    });
                }
                for call in assistant.tool_calls() {
                    let arguments = serde_json::from_str(call.arguments.get()).unwrap_or_default();
                    transcript.push(TranscriptItem::Tool {
                        render_result: None,
                        id: call.id,
                        name: call.name,
                        detail: summarize_tool_args(&arguments),
                        input: format_tool_input(&arguments),
                        output: None,
                        state: ToolState::Pending,
                    });
                }
            }
            Message::ToolResult(result) => {
                let state = if result.is_error {
                    let error = user_text(&result.content);
                    ToolState::Failed(if error.trim().is_empty() {
                        "Tool failed".to_string()
                    } else {
                        truncate_end(error.trim(), 120)
                    })
                } else {
                    ToolState::Succeeded
                };
                if let Some(TranscriptItem::Tool {
                    name,
                    output,
                    render_result,
                    state: current_state,
                    ..
                }) = transcript.iter_mut().rev().find(|item| {
                    matches!(item, TranscriptItem::Tool { id, .. } if id == &result.tool_call_id)
                }) {
                    *name = result.tool_name.clone();
                    *output = Some(user_text(&result.content));
                    *render_result = Some(serde_json::to_value(result).unwrap_or_default());
                    *current_state = state;
                } else {
                    transcript.push(TranscriptItem::Tool {
                        render_result: Some(serde_json::to_value(result).unwrap_or_default()),
                        id: result.tool_call_id.clone(),
                        name: result.tool_name.clone(),
                        detail: None,
                        input: None,
                        output: Some(user_text(&result.content)),
                        state,
                    });
                }
            }
            Message::Custom(message) => {
                if message.display {
                    transcript.push(TranscriptItem::Custom {
                        entry: serde_json::to_value(message).unwrap_or_default(),
                        message: true,
                        fallback: format!(
                            "[{}]\n{}",
                            message.custom_type,
                            custom_content_text(&message.content)
                        ),
                    });
                }
            }
        }
        return;
    }
    if message.role() == "bashExecution"
        && let Some(value) = message.as_custom()
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(value.get())
    {
        let command = value
            .get("command")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let output = value
            .get("output")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let exit_code = value
            .get("exitCode")
            .and_then(serde_json::Value::as_i64)
            .and_then(|code| i32::try_from(code).ok());
        transcript.push(TranscriptItem::Shell {
            command: command.to_string(),
            output: output.to_string(),
            excluded_from_context: value
                .get("excludeFromContext")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            state: ShellState::Finished {
                exit_code,
                cancelled: value
                    .get("cancelled")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                timed_out: value
                    .get("timedOut")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                truncated: value
                    .get("truncated")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            },
        });
    } else if message.role() == "custom"
        && let Some(raw) = message.as_custom()
        && let Ok(custom) = serde_json::from_str::<pi_core::CustomMessage>(raw.get())
        && custom.display
    {
        transcript.push(TranscriptItem::Custom {
            entry: serde_json::to_value(&custom).unwrap_or_default(),
            message: true,
            fallback: format!(
                "[{}]\n{}",
                custom.custom_type,
                custom_content_text(&custom.content)
            ),
        });
    }
}

pub(in crate::tui) fn assistant_error(message: &pi_core::AssistantMessage) -> Option<String> {
    let has_tool_calls = !message.tool_calls().is_empty();
    match message.stop_reason {
        StopReason::Length => Some("Response was truncated before completion.".to_string()),
        StopReason::Aborted if !has_tool_calls => {
            let detail = message
                .error_message
                .as_deref()
                .map(str::trim)
                .filter(|detail| !detail.is_empty() && *detail != "Request was aborted")
                .unwrap_or("Operation aborted");
            Some(detail.to_string())
        }
        StopReason::Error if !has_tool_calls => {
            let detail = message
                .error_message
                .as_deref()
                .map(str::trim)
                .filter(|detail| !detail.is_empty())
                .unwrap_or("Unknown error");
            if detail
                .get(.."Error:".len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("Error:"))
            {
                Some(detail.to_string())
            } else {
                Some(format!("Error: {detail}"))
            }
        }
        _ => None,
    }
}

pub(in crate::tui) fn assistant_context_usage(message: &pi_core::AssistantMessage) -> u64 {
    pi_session::calculate_context_tokens(&message.usage)
}

pub(in crate::tui) fn session_entry_token_usage(entry: &SessionEntry) -> u64 {
    pi_session::session_entry_usage(entry).map_or(0, |usage| {
        usage
            .input
            .saturating_add(usage.output)
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write)
    })
}

pub(in crate::tui) fn latest_context_usage(
    messages: &[Message],
) -> pi_session::ContextUsageEstimate {
    let usage_info = messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, message)| {
            let Message::Assistant(assistant) = message else {
                return None;
            };
            if matches!(
                assistant.stop_reason,
                StopReason::Aborted | StopReason::Error
            ) {
                return None;
            }
            let tokens = pi_session::calculate_context_tokens(&assistant.usage);
            (tokens > 0).then_some((index, tokens))
        });
    let Some((index, usage_tokens)) = usage_info else {
        let converted = messages
            .iter()
            .cloned()
            .map(|message| {
                pi_session::AgentMessage::from_message(message)
                    .expect("runtime messages fit the session wire format")
            })
            .collect::<Vec<_>>();
        return pi_session::estimate_context_tokens(&converted);
    };
    let trailing_tokens = if index + 1 >= messages.len() {
        0
    } else {
        let trailing = messages[index + 1..]
            .iter()
            .cloned()
            .map(|message| {
                pi_session::AgentMessage::from_message(message)
                    .expect("runtime messages fit the session wire format")
            })
            .collect::<Vec<_>>();
        pi_session::estimate_context_tokens(&trailing).tokens
    };
    pi_session::ContextUsageEstimate {
        tokens: usage_tokens.saturating_add(trailing_tokens),
        usage_tokens,
        trailing_tokens,
        last_usage_index: Some(index),
    }
}

pub(in crate::tui) fn format_tool_input(value: &serde_json::Value) -> Option<String> {
    serde_json::to_string_pretty(value).ok()
}

pub(in crate::tui) fn format_tool_result(result: &pi_core::ToolResult) -> String {
    let mut parts = result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if let Some(details) = &result.details
        && let Ok(details) = serde_json::to_string_pretty(details)
    {
        parts.push(details);
    }
    parts.join("\n")
}

pub(in crate::tui) fn summarize_tool_args(value: &serde_json::Value) -> Option<String> {
    let object = value.as_object()?;
    for key in [
        "path",
        "file_path",
        "command",
        "pattern",
        "query",
        "name",
        "url",
    ] {
        if let Some(value) = object.get(key).and_then(serde_json::Value::as_str)
            && !value.is_empty()
        {
            return Some(value.replace('\n', " "));
        }
    }
    if object.is_empty() {
        None
    } else {
        serde_json::to_string(value).ok()
    }
}

pub(in crate::tui) fn tool_result_text(result: &pi_core::ToolResult) -> String {
    let text = result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.trim()),
            _ => None,
        })
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        "Tool failed".to_string()
    } else {
        truncate_end(&text, 120)
    }
}

pub(in crate::tui) fn truncate_end(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    let mut output = String::new();
    let mut width = 0usize;
    for character in text.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if width.saturating_add(character_width) > max_width.saturating_sub(1) {
            break;
        }
        output.push(character);
        width = width.saturating_add(character_width);
    }
    output.push('…');
    output
}

#[cfg(test)]
pub(in crate::tui) fn truncate_start(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    let mut tail = Vec::new();
    let mut width = 0usize;
    for character in text.chars().rev() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if width.saturating_add(character_width) > max_width.saturating_sub(1) {
            break;
        }
        tail.push(character);
        width = width.saturating_add(character_width);
    }
    tail.reverse();
    format!("…{}", tail.into_iter().collect::<String>())
}
