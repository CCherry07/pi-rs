use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use pi_core::{
    ContentBlock, Message, ModelId, ProviderId, StopReason, ToolCallId, ToolResultMessage,
    UserMessage,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{json, value::RawValue};

use crate::history::ProjectedSessionEntry;
use crate::history::{
    AgentMessage, CustomEntry, HistoryError, MAIN_LANE, SessionDocument, SessionEntry,
    SessionRecord, SharedSessionRecord,
};

const BRANCH_SUMMARY_PREFIX: &str =
    "The following is a summary of a branch that this conversation came back from:\n\n<summary>\n";
const BRANCH_SUMMARY_SUFFIX: &str = "</summary>";
const COMPACTION_SUMMARY_PREFIX: &str = "The conversation history before this point was compacted into the following summary:\n\n<summary>\n";
const COMPACTION_SUMMARY_SUFFIX: &str = "\n</summary>";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionModel {
    pub provider: ProviderId,
    pub model_id: ModelId,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionContext {
    pub messages: Vec<AgentMessage>,
    pub thinking_level: String,
    pub model: Option<SessionModel>,
    pub active_tool_names: Option<Vec<String>>,
}

pub type ContextEntryTransform =
    Arc<dyn Fn(&[SharedSessionRecord]) -> Vec<SharedSessionRecord> + Send + Sync>;
pub type CustomEntryContextMessageProjector =
    Arc<dyn Fn(&CustomEntry, usize, &[SharedSessionRecord]) -> Vec<AgentMessage> + Send + Sync>;

#[derive(Clone, Default)]
pub struct SessionContextBuildOptions {
    pub entry_transforms: Vec<ContextEntryTransform>,
    pub entry_projectors: HashMap<String, CustomEntryContextMessageProjector>,
}

/// Applies Pi's built-in context boundary: only the latest compaction and the
/// entries after it remain. The compaction's retained tail is materialized by
/// `session_entry_to_context_messages` rather than spliced into the tree.
pub fn default_context_entry_transform(
    path_entries: &[SharedSessionRecord],
) -> Vec<SharedSessionRecord> {
    match path_entries
        .iter()
        .rposition(|record| matches!(record.entry.as_ref(), SessionEntry::Compaction(_)))
    {
        Some(index) => path_entries[index..].to_vec(),
        None => path_entries.to_vec(),
    }
}

pub fn build_context_entries(
    path_entries: &[SharedSessionRecord],
    options: &SessionContextBuildOptions,
) -> Vec<SharedSessionRecord> {
    let mut entries = default_context_entry_transform(path_entries);
    for transform in &options.entry_transforms {
        entries = transform(&entries);
    }
    entries
}

pub fn session_entry_to_context_messages(
    record: &SessionRecord,
    index: usize,
    entries: &[SharedSessionRecord],
    options: &SessionContextBuildOptions,
) -> Result<Vec<AgentMessage>, HistoryError> {
    session_entry_to_context_messages_inner(record, index, Some(entries), options)
}

fn session_entry_to_context_messages_inner(
    record: &SessionRecord,
    index: usize,
    entries: Option<&[SharedSessionRecord]>,
    options: &SessionContextBuildOptions,
) -> Result<Vec<AgentMessage>, HistoryError> {
    let messages = match record.entry.as_ref() {
        SessionEntry::Message(message) => {
            if matches!(
                message.message.as_standard(),
                Some(Message::Assistant(assistant)) if assistant.stop_reason == StopReason::Deferred
            ) {
                Vec::new()
            } else {
                vec![message.message.clone()]
            }
        }
        SessionEntry::CustomMessage(message) => {
            let message = message.to_message(record.timestamp_ms);
            vec![AgentMessage::from_message(message).map_err(HistoryError::from)?]
        }
        SessionEntry::Compaction(compaction) => {
            let prefix = 1 + usize::from(compaction.system_message.is_some());
            let mut messages = Vec::with_capacity(compaction.retained_tail.len() + prefix);
            if let Some(system) = &compaction.system_message {
                messages.push(system.as_message().clone());
            }
            messages.push(
                AgentMessage::custom(
                    crate::raw_json::document(&json!({
                    "role": "compactionSummary",
                    "summary": compaction.summary,
                    "tokensBefore": compaction.tokens_before,
                    "timestamp": record.timestamp_ms,
                    }))
                    .map_err(HistoryError::InvalidPayload)?,
                )
                .map_err(HistoryError::from)?,
            );
            messages.extend(compaction.retained_tail.clone());
            messages
        }
        SessionEntry::BranchSummary(summary) if !summary.summary.is_empty() => {
            vec![
                AgentMessage::custom(
                    crate::raw_json::document(&json!({
                    "role": "branchSummary",
                    "summary": summary.summary,
                    "fromId": summary.from_id,
                    "timestamp": record.timestamp_ms,
                    }))
                    .map_err(HistoryError::InvalidPayload)?,
                )
                .map_err(HistoryError::from)?,
            ]
        }
        SessionEntry::Custom(_) if crate::history::provenance::is_seed(&record.entry) => {
            crate::history::provenance::read_seed(&record.entry)
                .map_or_else(Vec::new, |seed| seed.messages)
        }
        SessionEntry::Custom(custom) => {
            let messages = entries
                .and_then(|entries| {
                    options
                        .entry_projectors
                        .get(&custom.custom_type)
                        .map(|projector| projector(custom, index, entries))
                })
                .unwrap_or_default();
            for message in &messages {
                validate_projector_message(message)?;
            }
            messages
        }
        SessionEntry::ModelChange(_)
        | SessionEntry::ThinkingLevelChange(_)
        | SessionEntry::ActiveToolsChange(_)
        | SessionEntry::BranchSummary(_)
        | SessionEntry::ContextEdit(_) => Vec::new(),
    };
    Ok(messages)
}

pub(crate) fn build_default_session_context_from_refs(
    path_entries: &[&SharedSessionRecord],
) -> Result<SessionContext, HistoryError> {
    if path_entries
        .iter()
        .any(|record| matches!(record.entry.as_ref(), SessionEntry::ContextEdit(_)))
    {
        return build_session_context(
            &path_entries
                .iter()
                .map(|entry| Arc::clone(entry))
                .collect::<Vec<_>>(),
            &SessionContextBuildOptions::default(),
        );
    }
    let mut thinking_level = "off".to_string();
    let mut model = None;
    let mut active_tool_names = None;
    for record in path_entries {
        match record.entry.as_ref() {
            SessionEntry::ThinkingLevelChange(change) => {
                thinking_level.clone_from(&change.thinking_level);
            }
            SessionEntry::ModelChange(change) => {
                model = Some(SessionModel {
                    provider: change.provider.clone(),
                    model_id: change.model_id.clone(),
                });
            }
            SessionEntry::Message(message) => {
                if let Some(Message::Assistant(assistant)) = message.message.as_standard()
                    && assistant.provider.as_str() != "unknown"
                    && assistant.model.as_str() != "unknown"
                {
                    model = Some(SessionModel {
                        provider: assistant.provider.clone(),
                        model_id: assistant.model.clone(),
                    });
                }
            }
            SessionEntry::ActiveToolsChange(change) => {
                active_tool_names = Some(change.active_tool_names.clone());
            }
            SessionEntry::Compaction(_)
            | SessionEntry::BranchSummary(_)
            | SessionEntry::CustomMessage(_)
            | SessionEntry::Custom(_)
            | SessionEntry::ContextEdit(_) => {}
        }
    }

    let context_start = path_entries
        .iter()
        .rposition(|record| matches!(record.entry.as_ref(), SessionEntry::Compaction(_)))
        .unwrap_or(0);
    let options = SessionContextBuildOptions::default();
    let mut messages = Vec::new();
    for (index, record) in path_entries[context_start..].iter().enumerate() {
        messages.extend(session_entry_to_context_messages_inner(
            record, index, None, &options,
        )?);
    }
    Ok(SessionContext {
        messages,
        thinking_level,
        model,
        active_tool_names,
    })
}

pub fn build_session_context(
    path_entries: &[SharedSessionRecord],
    options: &SessionContextBuildOptions,
) -> Result<SessionContext, HistoryError> {
    let messages = project_session_entries(path_entries, options)?
        .into_iter()
        .flat_map(|entry| entry.messages)
        .collect();
    Ok(context_from_messages(path_entries, messages))
}

/// Reads provenance and context from the same projection. Callers using custom,
/// potentially stateful projectors must preserve their existing invocation order.
pub(crate) fn build_session_context_and_entries(
    path: &[SharedSessionRecord],
    options: &SessionContextBuildOptions,
) -> Result<(SessionContext, Vec<ProjectedSessionEntry>), HistoryError> {
    let entries = project_session_entries(path, options)?;
    let messages = entries
        .iter()
        .flat_map(|entry| entry.messages.iter().cloned())
        .collect();
    Ok((context_from_messages(path, messages), entries))
}

fn context_from_messages(
    path_entries: &[SharedSessionRecord],
    messages: Vec<AgentMessage>,
) -> SessionContext {
    // Configuration derives from the full path, not the post-compaction
    // projection. This is the subtle but intentional v4 behavior.
    let mut thinking_level = "off".to_string();
    let mut model = None;
    let mut active_tool_names = None;
    for record in path_entries {
        match record.entry.as_ref() {
            SessionEntry::ThinkingLevelChange(change) => {
                thinking_level.clone_from(&change.thinking_level);
            }
            SessionEntry::ModelChange(change) => {
                model = Some(SessionModel {
                    provider: change.provider.clone(),
                    model_id: change.model_id.clone(),
                });
            }
            SessionEntry::Message(message) => {
                if let Some(Message::Assistant(assistant)) = message.message.as_standard()
                    && assistant.provider.as_str() != "unknown"
                    && assistant.model.as_str() != "unknown"
                {
                    model = Some(SessionModel {
                        provider: assistant.provider.clone(),
                        model_id: assistant.model.clone(),
                    });
                }
            }
            SessionEntry::ActiveToolsChange(change) => {
                active_tool_names = Some(change.active_tool_names.clone());
            }
            SessionEntry::Compaction(_)
            | SessionEntry::BranchSummary(_)
            | SessionEntry::CustomMessage(_)
            | SessionEntry::Custom(_)
            | SessionEntry::ContextEdit(_) => {}
        }
    }

    SessionContext {
        messages,
        thinking_level,
        model,
        active_tool_names,
    }
}

pub fn project_session_entries(
    path: &[SharedSessionRecord],
    options: &SessionContextBuildOptions,
) -> Result<Vec<ProjectedSessionEntry>, HistoryError> {
    let entries = build_context_entries(path, options);
    let edits = entries
        .iter()
        .filter_map(|record| match record.entry.as_ref() {
            SessionEntry::ContextEdit(edit) => Some((edit.target_id.as_str(), edit)),
            _ => None,
        })
        .collect::<HashMap<_, _>>();
    let mut output = Vec::new();
    for (index, record) in entries.iter().enumerate() {
        let mut messages = session_entry_to_context_messages(record, index, &entries, options)?;
        if let SessionEntry::Compaction(compaction) = record.entry.as_ref() {
            let end = path
                .iter()
                .position(|entry| entry.id == record.id)
                .unwrap_or(path.len());
            let ids = retained_entry_ids(compaction, &path[..end], options)?;
            let prefix = 1 + usize::from(compaction.system_message.is_some());
            let tail = messages.split_off(prefix.min(messages.len()));
            output.push(ProjectedSessionEntry {
                source_entry: record.clone(),
                messages,
            });
            let mut retained = Vec::new();
            for (message, id) in tail.into_iter().zip(ids) {
                let source = id
                    .as_deref()
                    .and_then(|id| path.iter().find(|entry| entry.id == id))
                    .unwrap_or(record);
                let messages = match id.as_deref().and_then(|id| edits.get(id)) {
                    Some(edit) => edit
                        .apply(&message)
                        .map_err(HistoryError::from)?
                        .into_iter()
                        .collect(),
                    None => vec![message],
                };
                retained.push(ProjectedSessionEntry {
                    source_entry: source.clone(),
                    messages,
                });
            }
            output.extend(restore_invisible_retained_entries(
                retained,
                compaction.first_kept_entry_id.as_deref(),
                &path[..end],
                options,
            ));
        } else {
            if let Some(edit) = edits.get(record.id.as_str()) {
                let mut edited = Vec::with_capacity(messages.len());
                for message in &messages {
                    if let Some(message) = edit.apply(message).map_err(HistoryError::from)? {
                        edited.push(message);
                    }
                }
                messages = edited;
            }
            output.push(ProjectedSessionEntry {
                source_entry: record.clone(),
                messages,
            });
        }
    }
    Ok(output)
}

/// Retained snapshots remain authoritative for model-visible context. An explicit
/// cut also preserves invisible source identities (metadata, omissions, old
/// checkpoints) needed by the next cut. Never infer a raw range for old records
/// or impose raw ordering on an extension's unproven/reordered snapshots.
fn restore_invisible_retained_entries(
    retained: Vec<ProjectedSessionEntry>,
    first_kept_id: Option<&str>,
    path: &[SharedSessionRecord],
    options: &SessionContextBuildOptions,
) -> Vec<ProjectedSessionEntry> {
    let Some(start) = first_kept_id.and_then(|id| path.iter().position(|entry| entry.id == id))
    else {
        return retained;
    };
    let range = &path[start..];
    let positions = range
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.id.as_str(), index))
        .collect::<HashMap<_, _>>();
    let mut previous = 0;
    for entry in &retained {
        let Some(&index) = positions.get(entry.source_entry.id.as_str()) else {
            return retained;
        };
        if index < previous {
            return retained;
        }
        previous = index;
    }
    let edits = path
        .iter()
        .filter_map(|entry| match entry.entry.as_ref() {
            SessionEntry::ContextEdit(edit) => Some((edit.target_id.as_str(), edit)),
            _ => None,
        })
        .collect::<HashMap<_, _>>();
    let mut retained = retained.into_iter().peekable();
    let mut output = Vec::new();
    for source in range {
        if retained
            .peek()
            .is_some_and(|entry| entry.source_entry.id == source.id)
        {
            while retained
                .peek()
                .is_some_and(|entry| entry.source_entry.id == source.id)
            {
                output.push(retained.next().expect("peeked retained entry"));
            }
            continue;
        }
        let invisible = match source.entry.as_ref() {
            SessionEntry::Message(message) => {
                edits
                    .get(source.id.as_str())
                    .is_some_and(|edit| edit.replacement.is_none())
                    || matches!(message.message.as_standard(), Some(Message::Assistant(value)) if value.stop_reason == StopReason::Deferred)
            }
            SessionEntry::CustomMessage(_) => edits
                .get(source.id.as_str())
                .is_some_and(|edit| edit.replacement.is_none()),
            SessionEntry::Custom(custom) => {
                !crate::history::provenance::is_seed(source.entry.as_ref())
                    && !options.entry_projectors.contains_key(&custom.custom_type)
            }
            SessionEntry::BranchSummary(_) => false,
            SessionEntry::Compaction(_)
            | SessionEntry::ContextEdit(_)
            | SessionEntry::ModelChange(_)
            | SessionEntry::ThinkingLevelChange(_)
            | SessionEntry::ActiveToolsChange(_) => true,
        };
        if invisible {
            output.push(ProjectedSessionEntry {
                source_entry: source.clone(),
                messages: Vec::new(),
            });
        }
    }
    output
}

fn retained_entry_ids(
    compaction: &crate::history::CompactionEntry,
    path: &[SharedSessionRecord],
    options: &SessionContextBuildOptions,
) -> Result<Vec<Option<String>>, HistoryError> {
    if compaction.retained_entry_ids.len() == compaction.retained_tail.len() {
        return Ok(compaction.retained_entry_ids.clone());
    }
    // Older v4 checkpoints have snapshots only. Match their retained messages in order.
    let mut cursor = path.len();
    let mut ids = compaction
        .retained_tail
        .iter()
        .rev()
        .map(|message| {
            let mut found = None;
            for index in (0..cursor).rev() {
                let entry = &path[index];
                if matches!(entry.entry.as_ref(), SessionEntry::Compaction(_)) {
                    continue;
                }
                if session_entry_to_context_messages_inner(entry, 0, None, options)?
                    .iter()
                    .any(|candidate| candidate == message)
                {
                    found = Some(index);
                    break;
                }
            }
            Ok(found.map(|index| {
                cursor = index;
                path[index].id.clone()
            }))
        })
        .collect::<Result<Vec<_>, HistoryError>>()?;
    ids.reverse();
    Ok(ids)
}

pub fn annotate_compaction(
    compaction: &mut crate::history::CompactionEntry,
    path: &[SharedSessionRecord],
    options: &SessionContextBuildOptions,
) -> Result<(), HistoryError> {
    let projected = project_session_entries(path, options)?;
    let candidates = projected
        .iter()
        .flat_map(|entry| {
            entry
                .messages
                .iter()
                .map(move |message| (&entry.source_entry.id, message))
        })
        .collect::<Vec<_>>();
    let mut cursor = candidates.len();
    let mut ids = compaction
        .retained_tail
        .iter()
        .rev()
        .map(|message| {
            let found = candidates[..cursor]
                .iter()
                .rposition(|(_, candidate)| *candidate == message);
            found.map(|index| {
                cursor = index;
                candidates[index].0.clone()
            })
        })
        .collect::<Vec<_>>();
    ids.reverse();
    compaction.retained_entry_ids = ids;
    Ok(())
}

pub fn validate_context_edit(
    edit: &crate::history::ContextEditEntry,
    path: &[SharedSessionRecord],
) -> Result<(), HistoryError> {
    let target = path
        .iter()
        .find(|entry| entry.id == edit.target_id)
        .ok_or_else(|| {
            HistoryError::InvalidEntry(format!(
                "context edit target {} is not on the active branch",
                edit.target_id
            ))
        })?;
    let message = match target.entry.as_ref() {
        SessionEntry::Message(entry)
            if matches!(entry.message.role(), "user" | "assistant" | "toolResult") =>
        {
            entry.message.clone()
        }
        SessionEntry::CustomMessage(entry) => {
            let message = entry.to_message(target.timestamp_ms);
            AgentMessage::from_message(message).map_err(HistoryError::from)?
        }
        _ => {
            return Err(HistoryError::InvalidEntry(format!(
                "entry {} does not contribute editable model content",
                edit.target_id
            )));
        }
    };
    if edit.replacement.is_some() && edit.apply(&message).map_err(HistoryError::from)?.is_none() {
        return Err(HistoryError::InvalidEntry(
            "invalid context edit content for target role".into(),
        ));
    }
    Ok(())
}

impl SessionContext {
    /// Applies Pi's session-level `convertToLlm` projection. Extension roles unknown
    /// to the default converter remain in `messages` but are omitted here.
    /// Histories produced by older pi-rs versions may end a run immediately
    /// after an assistant tool call; synthesize failed results for those calls
    /// so providers receive a structurally valid message sequence.
    pub fn provider_messages(&self) -> Vec<Message> {
        let messages = self
            .messages
            .iter()
            .filter_map(agent_message_to_provider_message)
            .filter(|message| !is_interrupted_assistant(message))
            .collect();
        repair_dangling_tool_calls(messages)
    }

    /// Rebuilds agent state without collapsing Pi custom messages into their
    /// provider-facing user-message projection.
    pub fn runtime_messages(&self) -> Vec<Message> {
        let messages = self
            .messages
            .iter()
            .filter_map(agent_message_to_runtime_message)
            .collect();
        repair_dangling_tool_calls(messages)
    }
}

pub(crate) fn is_interrupted_assistant(message: &Message) -> bool {
    matches!(
        message,
        Message::Assistant(assistant)
            if matches!(assistant.stop_reason, StopReason::Error | StopReason::Aborted)
    )
}

fn repair_dangling_tool_calls(messages: Vec<Message>) -> Vec<Message> {
    let mut repaired = Vec::with_capacity(messages.len());
    let mut pending = Vec::<(ToolCallId, String, i64)>::new();

    let mut held_system = Vec::new();
    for message in messages {
        if matches!(message, Message::System(_)) && !pending.is_empty() {
            held_system.push(message);
            continue;
        }
        if !matches!(message, Message::ToolResult(_)) {
            append_missing_tool_results(&mut repaired, &mut pending);
            repaired.append(&mut held_system);
        }
        match &message {
            Message::Assistant(assistant) => {
                if !matches!(
                    assistant.stop_reason,
                    StopReason::Error | StopReason::Aborted
                ) {
                    pending.extend(
                        assistant.tool_calls().into_iter().map(|call| {
                            (call.id.clone(), call.name.clone(), assistant.timestamp_ms)
                        }),
                    );
                }
            }
            Message::ToolResult(result) => {
                if let Some(index) = pending
                    .iter()
                    .position(|(id, _, _)| id == &result.tool_call_id)
                {
                    pending.remove(index);
                }
            }
            Message::System(_) | Message::User(_) | Message::Custom(_) => {}
        }
        repaired.push(message);
    }
    append_missing_tool_results(&mut repaired, &mut pending);
    repaired.append(&mut held_system);
    repaired
}

fn append_missing_tool_results(
    messages: &mut Vec<Message>,
    pending: &mut Vec<(ToolCallId, String, i64)>,
) {
    messages.extend(pending.drain(..).map(|(tool_call_id, tool_name, timestamp_ms)| {
        Message::tool_result(ToolResultMessage {
            duration_ms: None,
            content: vec![ContentBlock::Text(pi_core::TextContent::new(format!(
                "Tool call \"{tool_name}\" did not complete because the previous agent run ended before recording a result. Continue without assuming it succeeded."
            )))],
            tool_call_id,
            tool_name,
            details: None,
            usage: None,
            added_tool_names: None,
            is_error: true,
            timestamp_ms,
        })
    }));
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CustomMessageProjection {
    role: String,
    summary: Option<String>,
    content: Option<Arc<RawValue>>,
    #[serde(rename = "timestamp")]
    timestamp_ms: Option<i64>,
    command: Option<String>,
    output: Option<String>,
    cancelled: Option<bool>,
    exit_code: Option<i64>,
    truncated: Option<bool>,
    full_output_path: Option<String>,
    exclude_from_context: Option<bool>,
    #[serde(rename = "details")]
    _details: Option<Arc<RawValue>>,
}

fn custom_message_projection(value: &RawValue) -> Option<CustomMessageProjection> {
    deserialize_projection_field(value)
}

fn deserialize_projection_field<T: DeserializeOwned>(value: &RawValue) -> Option<T> {
    let mut deserializer = serde_json::Deserializer::from_str(value.get());
    deserializer.disable_recursion_limit();
    let value = T::deserialize(&mut deserializer).ok()?;
    deserializer.end().ok()?;
    Some(value)
}

fn validate_projector_message(message: &AgentMessage) -> Result<(), HistoryError> {
    serde_json::to_vec(message).map_err(|error| HistoryError::InvalidPayload(error.to_string()))?;
    if let Some(message) = message.as_standard() {
        message.clone().into_provider_message();
        return Ok(());
    }
    let Some(raw) = message.as_custom() else {
        return Ok(());
    };
    let projection = custom_message_projection(raw).ok_or_else(|| {
        HistoryError::InvalidPayload("custom projector produced invalid JSON".to_string())
    })?;
    let role = projection.role.as_str();
    let intentionally_omitted =
        role == "bashExecution" && projection.exclude_from_context == Some(true);
    let requires_conversion = matches!(
        role,
        "branchSummary" | "compactionSummary" | "custom" | "bashExecution"
    );
    if requires_conversion
        && !intentionally_omitted
        && agent_message_to_provider_message(message).is_none()
    {
        return Err(HistoryError::InvalidPayload(format!(
            "custom projector produced an invalid {role:?} message"
        )));
    }
    Ok(())
}

pub fn agent_message_to_provider_message(message: &AgentMessage) -> Option<Message> {
    if let Some(message) = message.as_standard() {
        return Some(message.clone().into_provider_message());
    }
    let projection = custom_message_projection(message.as_custom()?)?;
    match projection.role.as_str() {
        "branchSummary" => Some(Message::User(UserMessage::text(
            format!(
                "{BRANCH_SUMMARY_PREFIX}{}{BRANCH_SUMMARY_SUFFIX}",
                projection.summary?
            ),
            projection.timestamp_ms?,
        ))),
        "compactionSummary" => Some(Message::User(UserMessage::text(
            format!(
                "{COMPACTION_SUMMARY_PREFIX}{}{COMPACTION_SUMMARY_SUFFIX}",
                projection.summary?
            ),
            projection.timestamp_ms?,
        ))),
        "custom" => {
            let content = projection.content?;
            let content = match pi_core::json::raw_value_kind(&content) {
                pi_core::json::JsonKind::String => {
                    let text: String = deserialize_projection_field(&content)?;
                    vec![ContentBlock::Text(pi_core::TextContent::new(text))]
                }
                pi_core::json::JsonKind::Array => deserialize_projection_field(&content)?,
                _ => return None,
            };
            Some(Message::User(UserMessage {
                content,
                timestamp_ms: projection.timestamp_ms?,
            }))
        }
        "bashExecution" if projection.exclude_from_context == Some(true) => None,
        "bashExecution" => Some(Message::User(UserMessage::text(
            bash_execution_to_text(&projection)?,
            projection.timestamp_ms?,
        ))),
        _ => None,
    }
}

pub fn agent_message_to_runtime_message(message: &AgentMessage) -> Option<Message> {
    if let Some(message) = message.as_standard() {
        return Some(message.clone());
    }
    let raw = message.as_custom()?;
    let projection = custom_message_projection(raw)?;
    if projection.role == "custom" {
        return deserialize_projection_field(raw);
    }
    agent_message_to_provider_message(message)
}

fn bash_execution_to_text(value: &CustomMessageProjection) -> Option<String> {
    let command = value.command.as_deref()?;
    let output = value.output.as_deref()?;
    let mut text = format!("Ran `{command}`\n");
    if output.is_empty() {
        text.push_str("(no output)");
    } else {
        text.push_str("```\n");
        text.push_str(output);
        text.push_str("\n```");
    }
    if value.cancelled == Some(true) {
        text.push_str("\n\n(command cancelled)");
    } else if let Some(exit_code) = value.exit_code
        && exit_code != 0
    {
        text.push_str(&format!("\n\nCommand exited with code {exit_code}"));
    }
    if value.truncated == Some(true)
        && let Some(path) = value.full_output_path.as_deref()
    {
        text.push_str(&format!("\n\n[Output truncated. Full output: {path}]"));
    }
    Some(text)
}

impl SessionDocument {
    pub fn messages(&self) -> Vec<AgentMessage> {
        self.entries
            .iter()
            .filter_map(|record| match record.entry.as_ref() {
                SessionEntry::Message(message) => Some(message.message.clone()),
                SessionEntry::CustomMessage(message) => {
                    let message = message.to_message(record.timestamp_ms);
                    Some(
                        AgentMessage::from_message(message)
                            .expect("persisted custom message passed session admission"),
                    )
                }
                _ => None,
            })
            .collect()
    }

    pub fn leaf_id(&self, lane: &str) -> Result<Option<&str>, HistoryError> {
        self.lanes
            .iter()
            .find(|pointer| pointer.lane == lane)
            .map(|pointer| pointer.leaf_id.as_deref())
            .ok_or_else(|| HistoryError::InvalidLane(format!("lane not found: {lane}")))
    }

    pub fn branch(&self) -> Result<Vec<&SharedSessionRecord>, HistoryError> {
        self.branch_for_lane(MAIN_LANE)
    }

    pub fn branch_for_lane(&self, lane: &str) -> Result<Vec<&SharedSessionRecord>, HistoryError> {
        self.branch_at(self.leaf_id(lane)?)
    }

    pub fn branch_at(
        &self,
        leaf_id: Option<&str>,
    ) -> Result<Vec<&SharedSessionRecord>, HistoryError> {
        let by_id = self
            .entries
            .iter()
            .map(|record| (record.id.as_str(), record))
            .collect::<HashMap<_, _>>();
        let mut current = match leaf_id {
            Some(id) => Some(
                *by_id
                    .get(id)
                    .ok_or_else(|| HistoryError::NotFound(id.to_string()))?,
            ),
            None => None,
        };
        let mut visited = HashSet::new();
        let mut branch = Vec::new();
        while let Some(record) = current {
            if !visited.insert(record.id.as_str()) {
                return Err(HistoryError::InvalidEntry(format!(
                    "session branch contains a cycle at {}",
                    record.id
                )));
            }
            branch.push(record);
            current = match record.parent_id.as_deref() {
                Some(parent_id) => Some(*by_id.get(parent_id).ok_or_else(|| {
                    HistoryError::InvalidEntry(format!("entry not found: {parent_id}"))
                })?),
                None => None,
            };
        }
        branch.reverse();
        Ok(branch)
    }

    pub fn context(&self) -> Result<SessionContext, HistoryError> {
        self.context_with_options(&SessionContextBuildOptions::default())
    }

    pub fn context_with_options(
        &self,
        options: &SessionContextBuildOptions,
    ) -> Result<SessionContext, HistoryError> {
        self.context_at_with_options(self.leaf_id(MAIN_LANE)?, options)
    }

    pub fn context_at_with_options(
        &self,
        leaf_id: Option<&str>,
        options: &SessionContextBuildOptions,
    ) -> Result<SessionContext, HistoryError> {
        if options.entry_transforms.is_empty() && options.entry_projectors.is_empty() {
            let path = self.branch_at(leaf_id)?;
            return self
                .header
                .with_initial_tools(build_default_session_context_from_refs(&path)?);
        }
        let path = self
            .branch_at(leaf_id)?
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        self.header
            .with_initial_tools(build_session_context(&path, options)?)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pi_core::{
        AssistantMessage, ContentBlock, CustomMessageContent, Message, ModelId, ProviderId,
        StopReason, TextContent, ToolCall, Usage, UserMessage,
    };
    use serde_json::json;

    use super::*;
    use crate::history::{
        CompactionEntry, CustomEntry, CustomMessageEntry, MessageEntry, ModelChangeEntry,
        SessionEntry, ThinkingLevelEntry,
    };

    fn record(
        id: &str,
        seq: u64,
        parent_id: Option<&str>,
        entry: SessionEntry,
    ) -> SharedSessionRecord {
        Arc::new(SessionRecord {
            id: id.to_string(),
            seq,
            parent_id: parent_id.map(str::to_string),
            timestamp_ms: i64::try_from(seq).unwrap(),
            entry: Arc::new(entry),
            raw: None,
        })
    }

    fn agent_message(message: Message) -> AgentMessage {
        AgentMessage::from_message(message).unwrap()
    }

    fn user(text: &str) -> AgentMessage {
        agent_message(Message::User(UserMessage::text(text, 1)))
    }

    fn assistant(text: &str, stop_reason: StopReason) -> AgentMessage {
        agent_message(Message::assistant(AssistantMessage {
            duration_ms: None,
            thinking_level: None,
            content: vec![ContentBlock::Text(TextContent::new(text))],
            provider_thinking_level: None,
            api: "anthropic-messages".to_string(),
            provider: ProviderId::new("anthropic"),
            model: ModelId::new("claude"),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason,
            error_message: None,
            deferred: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp_ms: 1,
        }))
    }

    fn assistant_tool_call(id: &str, name: &str) -> AgentMessage {
        agent_message(Message::assistant(AssistantMessage {
            duration_ms: None,
            thinking_level: None,
            content: vec![ContentBlock::ToolCall(ToolCall::new(
                id,
                name,
                crate::test_raw_json(json!({})),
            ))],
            provider_thinking_level: None,
            api: "openai-completions".to_string(),
            provider: ProviderId::new("openai"),
            model: ModelId::new("gpt"),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            error_message: None,
            deferred: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp_ms: 2,
        }))
    }

    #[test]
    fn isolated_fork_excludes_the_whole_active_batch_even_after_a_sibling_result() {
        let current = assistant_tool_call("child-b", "subagent");
        let mut entries = vec![
            record(
                "user",
                1,
                None,
                SessionEntry::message(user("current request")),
            ),
            record(
                "batch",
                2,
                Some("user"),
                SessionEntry::message(current.clone()),
            ),
        ];
        let first =
            crate::history::provenance::fork_entries(&entries, current.as_standard()).to_vec();
        entries.push(record(
            "result",
            3,
            Some("batch"),
            SessionEntry::message(agent_message(Message::ToolResult(
                ToolResultMessage {
                    duration_ms: None,
                    tool_call_id: ToolCallId::new("child-a"),
                    tool_name: "subagent".into(),
                    content: vec![ContentBlock::Text(TextContent::new("sibling finished"))],
                    details: None,
                    is_error: false,
                    usage: None,
                    added_tool_names: None,
                    timestamp_ms: 3,
                }
                .into(),
            ))),
        ));
        let second = crate::history::provenance::fork_entries(&entries, current.as_standard());
        assert_eq!(first, second);
        assert_eq!(
            build_session_context(second, &Default::default())
                .unwrap()
                .provider_messages(),
            vec![Message::User(UserMessage::text("current request", 1))]
        );
        assert_eq!(
            crate::history::provenance::fork_entries(&entries, None),
            entries
        );
        // A message_end hook may run before the current assistant reaches the log.
        let not_persisted = assistant_tool_call("next-batch", "subagent");
        assert_eq!(
            crate::history::provenance::fork_entries(&entries, not_persisted.as_standard()),
            entries
        );
    }

    #[test]
    fn invisible_retention_requires_explicit_ordered_provenance_and_never_changes_snapshots() {
        let path = vec![
            record("a", 1, None, SessionEntry::message(user("a"))),
            record(
                "meta",
                2,
                Some("a"),
                SessionEntry::Custom(CustomEntry {
                    custom_type: "opaque".into(),
                    data: None,
                }),
            ),
            record("b", 3, Some("meta"), SessionEntry::message(user("b"))),
        ];
        let a = ProjectedSessionEntry {
            source_entry: path[0].clone(),
            messages: vec![user("snapshot a")],
        };
        let b = ProjectedSessionEntry {
            source_entry: path[2].clone(),
            messages: vec![user("snapshot b")],
        };
        let options = SessionContextBuildOptions::default();
        let retained = vec![a.clone(), b.clone()];
        let expanded =
            restore_invisible_retained_entries(retained.clone(), Some("a"), &path, &options);
        assert_eq!(
            expanded
                .iter()
                .map(|entry| entry.source_entry.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "meta", "b"]
        );
        assert_eq!(
            expanded
                .into_iter()
                .flat_map(|entry| entry.messages)
                .collect::<Vec<_>>(),
            [user("snapshot a"), user("snapshot b")]
        );
        for (snapshots, hint) in [
            (retained.clone(), None),
            (retained, Some("missing")),
            (vec![b, a.clone()], Some("a")),
        ] {
            assert_eq!(
                restore_invisible_retained_entries(snapshots.clone(), hint, &path, &options),
                snapshots
            );
        }
        // A hook can intentionally retain only a subset. Do not resurrect its omitted user.
        let partial =
            restore_invisible_retained_entries(vec![a.clone()], Some("a"), &path, &options);
        assert_eq!(
            partial
                .into_iter()
                .flat_map(|entry| entry.messages)
                .collect::<Vec<_>>(),
            [user("snapshot a")]
        );
        // Unknown custom projection is not evidence of invisibility; never call it again.
        let mut options = options;
        options.entry_projectors.insert(
            "opaque".into(),
            Arc::new(|_, _, _| panic!("must not reproject")),
        );
        assert_eq!(
            restore_invisible_retained_entries(vec![a.clone()], Some("a"), &path, &options),
            vec![a]
        );
    }

    #[test]
    fn latest_compaction_materializes_retained_tail_and_preserves_full_path_state() {
        let path = vec![
            record("old", 1, None, SessionEntry::message(user("old"))),
            record(
                "compact",
                2,
                Some("old"),
                SessionEntry::Compaction(CompactionEntry {
                    first_kept_entry_id: None,
                    from_hook: None,
                    system_message: None,
                    retained_entry_ids: Vec::new(),
                    summary: "summary".to_string(),
                    retained_tail: vec![user("retained"), assistant("answer", StopReason::Stop)],
                    tokens_before: 100,
                    details: None,
                    usage: None,
                }),
            ),
            record(
                "model",
                3,
                Some("compact"),
                SessionEntry::ModelChange(ModelChangeEntry {
                    provider: ProviderId::new("openai"),
                    model_id: ModelId::new("gpt-5"),
                }),
            ),
            record(
                "thinking",
                4,
                Some("model"),
                SessionEntry::ThinkingLevelChange(ThinkingLevelEntry {
                    thinking_level: "high".to_string(),
                }),
            ),
            record(
                "tail",
                5,
                Some("thinking"),
                SessionEntry::Message(MessageEntry {
                    message: user("tail"),
                    terminate: false,
                }),
            ),
        ];

        let context = build_session_context(&path, &SessionContextBuildOptions::default()).unwrap();
        let path_refs = path.iter().collect::<Vec<_>>();
        assert_eq!(
            build_default_session_context_from_refs(&path_refs).unwrap(),
            context
        );
        assert_eq!(context.messages.len(), 4);
        assert_eq!(
            context
                .messages
                .iter()
                .map(AgentMessage::role)
                .collect::<Vec<_>>(),
            vec!["compactionSummary", "user", "assistant", "user"]
        );
        assert_eq!(context.provider_messages().len(), 4);
        assert_eq!(context.thinking_level, "high");
        assert_eq!(context.model.unwrap().model_id.as_str(), "gpt-5");
    }

    #[test]
    fn transforms_run_after_compaction_and_custom_projectors_omit_deferred_handles() {
        let path = vec![
            record("user", 1, None, SessionEntry::message(user("hello"))),
            record(
                "deferred",
                2,
                Some("user"),
                SessionEntry::message(assistant("", StopReason::Deferred)),
            ),
            record(
                "custom",
                3,
                Some("deferred"),
                SessionEntry::Custom(CustomEntry {
                    custom_type: "note".to_string(),
                    data: Some(crate::test_raw_json(json!("project me"))),
                }),
            ),
        ];
        let mut options = SessionContextBuildOptions::default();
        options.entry_projectors.insert(
            "note".to_string(),
            Arc::new(|custom, _, _| {
                vec![user(&format!(
                    "note: {}",
                    custom
                        .data
                        .as_ref()
                        .and_then(|value| serde_json::from_str::<String>(value.get()).ok())
                        .unwrap()
                ))]
            }),
        );

        let context = build_session_context(&path, &options).unwrap();
        assert_eq!(context.messages.len(), 2);
    }

    #[test]
    fn malformed_known_custom_projector_output_is_rejected() {
        let path = vec![record(
            "custom",
            1,
            None,
            SessionEntry::Custom(CustomEntry {
                custom_type: "note".to_string(),
                data: None,
            }),
        )];
        let mut options = SessionContextBuildOptions::default();
        options.entry_projectors.insert(
            "note".to_string(),
            Arc::new(|_, _, _| {
                vec![
                    AgentMessage::custom(crate::test_raw_json(json!({
                        "role": "custom",
                        "customType": "notice",
                        "content": {"not": "valid custom content"},
                        "display": false,
                        "timestamp": 1
                    })))
                    .unwrap(),
                ]
            }),
        );

        let error = build_session_context(&path, &options).unwrap_err();
        assert!(error.to_string().contains("custom projector produced"));
    }

    #[test]
    fn default_provider_projection_matches_pi_custom_and_bash_messages() {
        let custom = AgentMessage::custom(crate::test_raw_json(json!({
            "role": "custom",
            "customType": "notice",
            "content": "visible",
            "display": true,
            "timestamp": 5
        })))
        .unwrap();
        let bash = AgentMessage::custom(crate::test_raw_json(json!({
            "role": "bashExecution",
            "command": "pwd",
            "output": "/repo",
            "exitCode": 0,
            "cancelled": false,
            "truncated": false,
            "timestamp": 6
        })))
        .unwrap();
        let hidden = AgentMessage::custom(crate::test_raw_json(json!({
            "role": "bashExecution",
            "command": "secret",
            "output": "hidden",
            "cancelled": false,
            "truncated": false,
            "excludeFromContext": true,
            "timestamp": 7
        })))
        .unwrap();
        let context = SessionContext {
            messages: vec![custom, bash, hidden],
            thinking_level: "off".to_string(),
            model: None,
            active_tool_names: None,
        };
        let projected = context.provider_messages();
        assert_eq!(projected.len(), 2);
        assert!(matches!(&projected[0], Message::User(user)
            if matches!(&user.content[0], ContentBlock::Text(text) if text.text == "visible")));
        assert!(matches!(&projected[1], Message::User(user)
            if matches!(&user.content[0], ContentBlock::Text(text) if text.text.contains("Ran `pwd`"))));
    }

    #[test]
    fn custom_message_entries_preserve_runtime_identity_and_project_to_provider_user_messages() {
        let entry = SessionEntry::CustomMessage(CustomMessageEntry {
            custom_type: "fixture-context".to_string(),
            content: CustomMessageContent::Text("injected context".to_string()),
            display: false,
            details: Some(crate::test_raw_json(json!({"source": "fixture"}))),
        });
        let wire = serde_json::to_value(&entry).unwrap();
        assert_eq!(wire["type"], "custom_message");
        assert_eq!(wire["customType"], "fixture-context");

        let context = build_session_context(
            &[record("custom", 5, None, entry)],
            &SessionContextBuildOptions::default(),
        )
        .unwrap();
        assert_eq!(context.messages[0].role(), "custom");
        assert!(matches!(
            &context.runtime_messages()[0],
            Message::Custom(message)
                if message.custom_type == "fixture-context"
                    && message.details.as_ref().is_some_and(|details| {
                        serde_json::from_str::<serde_json::Value>(details.get()).unwrap()
                            == json!({"source": "fixture"})
                    })
        ));
        assert!(matches!(
            &context.provider_messages()[0],
            Message::User(message)
                if matches!(&message.content[0], ContentBlock::Text(text) if text.text == "injected context")
        ));
    }

    #[test]
    fn provider_projection_repairs_a_dangling_tool_call_before_the_next_message() {
        let context = SessionContext {
            messages: vec![
                user("run this"),
                assistant_tool_call("call-missing", "bash"),
                user("continue"),
            ],
            thinking_level: "off".to_string(),
            model: None,
            active_tool_names: None,
        };

        let projected = context.provider_messages();

        assert_eq!(projected.len(), 4);
        assert!(matches!(&projected[2], Message::ToolResult(result)
            if result.tool_call_id.as_str() == "call-missing"
                && result.tool_name == "bash"
                && result.is_error));
        assert!(matches!(&projected[3], Message::User(_)));
    }

    #[test]
    fn provider_projection_omits_aborted_and_errored_assistant_messages_without_synthesizing_tool_results()
     {
        let mut aborted = match assistant_tool_call("call-aborted", "read")
            .as_standard()
            .unwrap()
        {
            Message::Assistant(message) => (**message).clone(),
            _ => unreachable!(),
        };
        aborted.stop_reason = StopReason::Aborted;
        aborted.error_message = Some("Request was aborted".to_string());
        aborted
            .content
            .insert(0, ContentBlock::Text(pi_core::TextContent::new("partial")));

        let mut errored = aborted.clone();
        errored.stop_reason = StopReason::Error;
        errored.error_message = Some("provider failed".to_string());

        let context = SessionContext {
            messages: vec![
                user("first question"),
                AgentMessage::from_message(Message::assistant(aborted)).unwrap(),
                AgentMessage::from_message(Message::assistant(errored)).unwrap(),
                user("continue"),
            ],
            thinking_level: "off".to_string(),
            model: None,
            active_tool_names: None,
        };

        let projected = context.provider_messages();
        assert_eq!(projected.len(), 2);
        assert!(matches!(&projected[0], Message::User(_)));
        assert!(matches!(&projected[1], Message::User(_)));
        assert!(
            context
                .runtime_messages()
                .iter()
                .all(|message| !matches!(message, Message::ToolResult(_))),
            "runtime_messages must not synthesize tool results for aborted or errored assistants"
        );
    }
}
