//! Pi-compatible JSON event projection shared by one-shot JSON and RPC modes.
//!
//! Product events remain strongly typed inside Rust. This module is the only
//! Adapter allowed to erase them into the coding-agent JSON wire, which keeps
//! cumulative assistant snapshots and Rust-only revision envelopes out of
//! externally consumed streams.

use std::sync::Arc;

use pi_core::{
    AgentEvent, AssistantMessage, AssistantStream, ContentBlock, Message, StopReason, StreamEvent,
    ToolResult,
};
use pi_session::{
    AgentMessage, AgentSession, AgentSessionEvent, CompactionEntry, SessionDocument, SessionEntry,
    SessionHeader, SessionRecord,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json, value::RawValue};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

pub fn session_header_json(header: &SessionHeader) -> Result<Value, String> {
    let timestamp = OffsetDateTime::from_unix_timestamp_nanos(
        i128::from(header.created_at).saturating_mul(1_000_000),
    )
    .map_err(|error| format!("invalid session timestamp: {error}"))?
    .format(&Rfc3339)
    .map_err(|error| format!("cannot format session timestamp: {error}"))?;
    let mut value = json!({
        "type": "session",
        "version": 3,
        "id": header.id,
        "timestamp": timestamp,
    });
    if let Some(cwd) = header.wire_field("cwd") {
        value["cwd"] = raw_json_value(cwd)?;
    }
    if let Some(metadata) = &header.metadata {
        let metadata = raw_json_value(metadata)?;
        if let Some(parent) = metadata
            .get("pi.coding-agent.parentSession")
            .and_then(Value::as_str)
        {
            value["parentSession"] = json!(parent);
        }
    }
    Ok(value)
}

/// Returns `None` for Rust-only diagnostic/shell lifecycle events that have no
/// coding-agent JSON equivalent. Every Pi event variant is projected explicitly;
/// no `Debug` strings or catch-all `unknown` records cross the wire.
pub fn session_event_json(
    event: AgentSessionEvent,
    session: &AgentSession,
) -> Result<Option<Value>, String> {
    let value = match event {
        AgentSessionEvent::Agent(event) => {
            let Some(value) = agent_event_json(*event)? else {
                return Ok(None);
            };
            value
        }
        AgentSessionEvent::AgentEnd {
            messages,
            will_retry,
        } => json!({"type":"agent_end","messages":messages,"willRetry":will_retry}),
        AgentSessionEvent::AgentSettled { aborted } => {
            json!({"type":"agent_settled", "aborted":aborted})
        }
        AgentSessionEvent::QueueUpdate {
            origin,
            steering,
            follow_up,
            ..
        } => {
            if origin == pi_session::QueueUpdateOrigin::Retimed {
                return Ok(None);
            }
            json!({"type":"queue_update","steering":steering,"followUp":follow_up})
        }
        AgentSessionEvent::CompactionStart { reason } => {
            json!({"type":"compaction_start","reason":compaction_reason(reason)})
        }
        AgentSessionEvent::CompactionEnd {
            reason,
            result,
            estimated_tokens_after,
            aborted,
            will_retry,
            error_message,
        } => {
            let mut object = Map::new();
            object.insert("type".to_string(), json!("compaction_end"));
            object.insert("reason".to_string(), json!(compaction_reason(reason)));
            object.insert("aborted".to_string(), json!(aborted));
            object.insert("willRetry".to_string(), json!(will_retry));
            if let Some(record) = result {
                let document = session
                    .history()
                    .load()
                    .map_err(|error| error.to_string())?;
                let mut result = compaction_result_json(&record, &document)?;
                if let Some(tokens) = estimated_tokens_after {
                    result["estimatedTokensAfter"] = json!(tokens);
                }
                object.insert("result".to_string(), result);
            }
            insert_optional(&mut object, "errorMessage", error_message)?;
            Value::Object(object)
        }
        AgentSessionEvent::AutoRetryStart {
            attempt,
            max_attempts,
            delay_ms,
            error_message,
        } => json!({
            "type":"auto_retry_start",
            "attempt":attempt,
            "maxAttempts":max_attempts,
            "delayMs":delay_ms,
            "errorMessage":error_message,
        }),
        AgentSessionEvent::AutoRetryEnd {
            success,
            attempt,
            final_error,
        } => {
            let mut object = Map::new();
            object.insert("type".to_string(), json!("auto_retry_end"));
            object.insert("success".to_string(), json!(success));
            object.insert("attempt".to_string(), json!(attempt));
            insert_optional(&mut object, "finalError", final_error)?;
            Value::Object(object)
        }
        AgentSessionEvent::SummarizationRetryScheduled {
            attempt,
            max_attempts,
            delay_ms,
            error_message,
        } => json!({
            "type":"summarization_retry_scheduled", "attempt":attempt, "maxAttempts":max_attempts,
            "delayMs":delay_ms, "errorMessage":error_message,
        }),
        AgentSessionEvent::SummarizationRetryAttemptStart { source } => match source {
            pi_session::SummarizationSource::Compaction { reason } => json!({
                "type":"summarization_retry_attempt_start", "source":"compaction", "reason":compaction_reason(reason),
            }),
            pi_session::SummarizationSource::BranchSummary => {
                json!({"type":"summarization_retry_attempt_start", "source":"branchSummary"})
            }
        },
        AgentSessionEvent::SummarizationRetryFinished => {
            json!({"type":"summarization_retry_finished"})
        }
        AgentSessionEvent::EntryAppended { entry, origin } => {
            if origin != pi_session::EntryAppendOrigin::Explicit {
                return Ok(None);
            }
            let document = session
                .history()
                .load()
                .map_err(|error| error.to_string())?;
            json!({"type":"entry_appended","entry":session_entry_json(&entry, &document)?})
        }
        AgentSessionEvent::SessionInfoChanged { name } => {
            let mut object = Map::new();
            object.insert("type".to_string(), json!("session_info_changed"));
            insert_optional(&mut object, "name", name)?;
            Value::Object(object)
        }
        AgentSessionEvent::PluginError { diagnostic } => json!({
            "type":"extension_error",
            "extensionPath":diagnostic.source_path.as_deref().unwrap_or(diagnostic.plugin_id.as_str()),
            "event":diagnostic.hook.as_str(),
            "error":diagnostic.raw_message.as_deref().unwrap_or(diagnostic.message.as_str()),
        }),
        AgentSessionEvent::ThinkingLevelChanged { level } => {
            json!({"type":"thinking_level_changed","level":level})
        }
        AgentSessionEvent::BashExecutionUpdate {
            request_id, delta, ..
        } => {
            let mut event = json!({"type":"bash_execution_update","delta":delta});
            if let Some(id) = request_id {
                event["id"] = json!(id);
            }
            event
        }
        AgentSessionEvent::PluginNotice { .. }
        | AgentSessionEvent::UsageRecorded { .. }
        | AgentSessionEvent::BashExecutionStart { .. }
        | AgentSessionEvent::BashExecutionEnd { .. } => return Ok(None),
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// Projects a read-only document for native frontends that reuse Pi's entry UI.
/// This does not open a runtime, repair a journal, or change its v4 storage format.
pub fn session_document_entries_json(document: &SessionDocument) -> Result<Vec<Value>, String> {
    document
        .entries
        .iter()
        .map(|record| session_entry_json(record, document))
        .collect()
}

/// Projects one v4 tree record into the current coding-agent v3 SessionEntry
/// wire used by JSON and RPC consumers.
pub(crate) fn session_entry_json(
    record: &SessionRecord,
    document: &SessionDocument,
) -> Result<Value, String> {
    if let SessionEntry::Custom(custom) = record.entry.as_ref()
        && custom.custom_type.starts_with("pi.coding-agent.legacy.")
        && let Some(original) = &custom.data
    {
        let mut original = raw_json_value(original)?;
        if original.is_object() {
            original["id"] = json!(record.id);
            original["parentId"] = json!(record.parent_id);
            original["timestamp"] = json!(timestamp_string(record.timestamp_ms)?);
            return Ok(original);
        }
    }
    let mut object = Map::new();
    object.insert("id".to_string(), json!(record.id));
    object.insert("parentId".to_string(), json!(record.parent_id));
    object.insert(
        "timestamp".to_string(),
        Value::String(timestamp_string(record.timestamp_ms)?),
    );
    match record.entry.as_ref() {
        SessionEntry::Message(message) => {
            object.insert("type".to_string(), json!("message"));
            object.insert("message".to_string(), json!(message.message));
        }
        SessionEntry::CustomMessage(message) => {
            object.insert("type".to_string(), json!("custom_message"));
            object.insert("customType".to_string(), json!(message.custom_type));
            object.insert("content".to_string(), json!(message.content));
            object.insert("display".to_string(), json!(message.display));
            if let Some(details) = &message.details {
                object.insert("details".to_string(), raw_json_value(details)?);
            }
        }
        SessionEntry::ModelChange(change) => {
            object.insert("type".to_string(), json!("model_change"));
            object.insert("provider".to_string(), json!(change.provider));
            object.insert("modelId".to_string(), json!(change.model_id));
        }
        SessionEntry::ThinkingLevelChange(change) => {
            object.insert("type".to_string(), json!("thinking_level_change"));
            object.insert("thinkingLevel".to_string(), json!(change.thinking_level));
        }
        SessionEntry::Compaction(compaction) => {
            object.insert("type".to_string(), json!("compaction"));
            let Value::Object(result) = compaction_result_json(record, document)? else {
                unreachable!("compaction result projection is always an object");
            };
            object.extend(result);
            if object["firstKeptEntryId"].is_null() {
                object.insert("firstKeptEntryId".into(), json!(record.id));
            }
            insert_optional(&mut object, "fromHook", compaction.from_hook)?;
            insert_optional(
                &mut object,
                "systemMessage",
                compaction.system_message.as_ref(),
            )?;
        }
        SessionEntry::BranchSummary(summary) => {
            object.insert("type".to_string(), json!("branch_summary"));
            object.insert("fromId".to_string(), json!(summary.from_id));
            object.insert("summary".to_string(), json!(summary.summary));
            insert_optional(&mut object, "fromHook", summary.from_hook)?;
            if let Some(details) = &summary.details {
                object.insert("details".to_string(), raw_json_value(details)?);
            }
            if let Some(usage) = &summary.usage {
                object.insert("usage".to_string(), json!(usage));
            }
        }
        SessionEntry::Custom(custom) => {
            object.insert("type".to_string(), json!("custom"));
            object.insert("customType".to_string(), json!(custom.custom_type));
            if let Some(data) = &custom.data {
                object.insert("data".to_string(), raw_json_value(data)?);
            }
        }
        SessionEntry::ContextEdit(edit) => {
            object.insert("type".into(), json!("context_edit"));
            object.insert("targetId".into(), json!(edit.target_id));
            object.insert("replacement".into(), json!(edit.replacement));
        }
        SessionEntry::ActiveToolsChange(change) => {
            object.insert("type".to_string(), json!("custom"));
            object.insert("customType".to_string(), json!("pi-rs.active_tools_change"));
            object.insert(
                "data".to_string(),
                json!({"activeToolNames":change.active_tool_names}),
            );
        }
    }
    Ok(Value::Object(object))
}

/// Projects the public coding-agent compaction result. The v4 journal stores
/// the retained messages; the tree record restores Pi's boundary entry ID.
pub(crate) fn compaction_result_json(
    record: &SessionRecord,
    document: &SessionDocument,
) -> Result<Value, String> {
    let SessionEntry::Compaction(compaction) = record.entry.as_ref() else {
        return Err(format!("session entry {} is not a compaction", record.id));
    };
    let mut object = Map::new();
    object.insert("summary".to_string(), json!(compaction.summary));
    object.insert(
        "firstKeptEntryId".to_string(),
        json!(first_kept_entry_id(record, compaction, document)),
    );
    object.insert("tokensBefore".to_string(), json!(compaction.tokens_before));
    if let Some(details) = &compaction.details {
        object.insert("details".to_string(), raw_json_value(details)?);
    }
    if let Some(usage) = &compaction.usage {
        object.insert("usage".to_string(), json!(usage));
    }
    Ok(Value::Object(object))
}

fn first_kept_entry_id(
    compaction_record: &SessionRecord,
    compaction: &CompactionEntry,
    document: &SessionDocument,
) -> Option<String> {
    if let Some(id) = &compaction.first_kept_entry_id {
        return Some(id.clone());
    }
    let first = compaction.retained_tail.first()?;
    if let Some(Some(id)) = compaction.retained_entry_ids.first() {
        return Some(id.clone());
    }
    let by_id = document
        .entries
        .iter()
        .map(|record| (record.id.as_str(), record))
        .collect::<std::collections::HashMap<_, _>>();
    let mut path = Vec::new();
    let mut current = compaction_record.parent_id.as_deref();
    while let Some(id) = current {
        let Some(record) = by_id.get(id) else {
            break;
        };
        path.push(*record);
        current = record.parent_id.as_deref();
    }
    path.into_iter()
        .rev()
        .find(|record| match record.entry.as_ref() {
            SessionEntry::Message(message) => &message.message == first,
            SessionEntry::CustomMessage(message) => {
                AgentMessage::from_message(message.to_message(record.timestamp_ms))
                    .ok()
                    .as_ref()
                    == Some(first)
            }
            _ => false,
        })
        .map(|record| record.id.clone())
        .or_else(|| compaction_record.parent_id.clone())
        .or_else(|| Some(compaction_record.id.clone()))
}

fn timestamp_string(timestamp_ms: i64) -> Result<String, String> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(timestamp_ms).saturating_mul(1_000_000))
        .map_err(|error| error.to_string())?
        .format(&Rfc3339)
        .map_err(|error| error.to_string())
}

fn agent_event_json(event: AgentEvent) -> Result<Option<Value>, String> {
    Ok(Some(match event {
        AgentEvent::AgentStart => json!({"type":"agent_start"}),
        AgentEvent::AgentEnd { messages } => {
            // Production session streams use AgentSessionEvent::AgentEnd,
            // which carries the session retry decision. Keep this fallback
            // for directly constructed core events.
            json!({"type":"agent_end","messages":messages,"willRetry":false})
        }
        AgentEvent::TurnStart => json!({"type":"turn_start"}),
        AgentEvent::TurnEnd {
            message,
            tool_results,
        } => {
            json!({"type":"turn_end","message":Message::Assistant(message),"toolResults":tool_results.into_iter().map(Message::tool_result).collect::<Vec<_>>()})
        }
        AgentEvent::MessageStart { message } => json!({"type":"message_start","message":message}),
        AgentEvent::MessageUpdate { stream, update } => {
            let Some(value) = message_update_json(&stream, update)? else {
                return Ok(None);
            };
            value
        }
        AgentEvent::MessageEnd { message } => json!({"type":"message_end","message":message}),
        AgentEvent::ToolExecutionStart {
            tool_call_id,
            tool_name,
            args,
        } => json!({
            "type":"tool_execution_start",
            "toolCallId":tool_call_id,
            "toolName":tool_name,
            "args":args,
        }),
        AgentEvent::ToolExecutionUpdate {
            tool_call_id,
            tool_name,
            args,
            partial_result,
        } => json!({
            "type":"tool_execution_update",
            "toolCallId":tool_call_id,
            "toolName":tool_name,
            "args":args,
            "partialResult":tool_result_json(&partial_result)?,
        }),
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            tool_name,
            result,
            is_error,
            duration_ms,
        } => {
            let mut event = json!({
                "type":"tool_execution_end",
                "toolCallId":tool_call_id,
                "toolName":tool_name,
                "result":tool_result_json(&result)?,
                "isError":is_error,
            });
            if let Some(duration) = duration_ms {
                event["durationMs"] = json!(duration);
            }
            event
        }
    }))
}

fn message_update_json(
    stream: &AssistantStream,
    update: Arc<StreamEvent>,
) -> Result<Option<Value>, String> {
    let mut usage = stream_snapshot(stream)?.usage;
    let assistant_message_event = match update.as_ref() {
        StreamEvent::Start { .. } => json!({"type":"start"}),
        StreamEvent::Metadata { .. } | StreamEvent::ContentMetadata { .. } => return Ok(None),
        StreamEvent::TextStart { content_index } => {
            json!({"type":"text_start","contentIndex":content_index})
        }
        StreamEvent::TextDelta {
            content_index,
            delta,
        } => json!({"type":"text_delta","contentIndex":content_index,"delta":delta}),
        StreamEvent::TextEnd { content_index, .. } => {
            let message = stream_snapshot(stream)?;
            usage = message.usage.clone();
            json!({
                "type":"text_end",
                "contentIndex":content_index,
                "content":text_at(&message, *content_index)?,
            })
        }
        StreamEvent::ThinkingStart { content_index } => {
            json!({"type":"thinking_start","contentIndex":content_index})
        }
        StreamEvent::ThinkingDelta {
            content_index,
            delta,
        } => json!({"type":"thinking_delta","contentIndex":content_index,"delta":delta}),
        StreamEvent::ThinkingEnd { content_index, .. } => {
            let message = stream_snapshot(stream)?;
            usage = message.usage.clone();
            json!({
                "type":"thinking_end",
                "contentIndex":content_index,
                "content":thinking_at(&message, *content_index)?,
            })
        }
        StreamEvent::ToolCallStart {
            content_index,
            id,
            name,
        } => json!({
            "type":"toolcall_start",
            "contentIndex":content_index,
            "id":id,
            "toolName":name,
        }),
        StreamEvent::ToolCallDelta {
            content_index,
            arguments_delta,
        } => json!({
            "type":"toolcall_delta",
            "contentIndex":content_index,
            "delta":arguments_delta,
        }),
        StreamEvent::ToolCallEnd { content_index, .. } => {
            let message = stream_snapshot(stream)?;
            usage = message.usage.clone();
            json!({
                "type":"toolcall_end",
                "contentIndex":content_index,
                "toolCall":tool_call_at(&message, *content_index)?,
            })
        }
        StreamEvent::Done {
            reason,
            usage: final_usage,
        } => {
            usage = final_usage.clone();
            let message = stream_snapshot(stream)?;
            match *reason {
                StopReason::Error | StopReason::Aborted => json!({
                    "type":"error",
                    "reason":reason,
                    "error":message,
                }),
                StopReason::Stop
                | StopReason::Length
                | StopReason::ToolUse
                | StopReason::Deferred => {
                    json!({"type":"done","reason":reason,"message":message})
                }
                StopReason::Pending => {
                    return Err("message_update done event has pending stop reason".to_string());
                }
            }
        }
    };
    Ok(Some(json!({
        "type":"message_update",
        "usage":usage,
        "assistantMessageEvent":assistant_message_event,
    })))
}

fn stream_snapshot(stream: &AssistantStream) -> Result<AssistantMessage, String> {
    stream
        .snapshot()
        .ok_or_else(|| format!("assistant stream {} is no longer available", stream.id()))
}

fn text_at(message: &AssistantMessage, index: usize) -> Result<&str, String> {
    match message.content.get(index) {
        Some(ContentBlock::Text(text)) => Ok(&text.text),
        _ => Err(format!("text event content at index {index} is not text")),
    }
}

fn thinking_at(message: &AssistantMessage, index: usize) -> Result<&str, String> {
    match message.content.get(index) {
        Some(ContentBlock::Thinking(thinking)) => Ok(&thinking.thinking),
        _ => Err(format!(
            "thinking event content at index {index} is not thinking"
        )),
    }
}

fn tool_call_at(message: &AssistantMessage, index: usize) -> Result<&ContentBlock, String> {
    match message.content.get(index) {
        Some(block @ ContentBlock::ToolCall(_)) => Ok(block),
        _ => Err(format!(
            "toolcall event content at index {index} is not a tool call"
        )),
    }
}

fn tool_result_json(result: &ToolResult) -> Result<Value, String> {
    let mut object = Map::new();
    object.insert("content".to_string(), json!(result.content));
    if let Some(structured) = &result.structured_content {
        object.insert("structuredContent".to_string(), raw_json_value(structured)?);
    }
    if let Some(details) = &result.details {
        object.insert("details".to_string(), raw_json_value(details)?);
    }
    if let Some(usage) = &result.usage {
        object.insert("usage".to_string(), json!(usage));
    }
    if let Some(names) = &result.added_tool_names {
        object.insert("addedToolNames".to_string(), json!(names));
    }
    if result.terminate {
        object.insert("terminate".to_string(), Value::Bool(true));
    }
    Ok(Value::Object(object))
}

pub(crate) fn raw_json_value(raw: &RawValue) -> Result<Value, String> {
    let mut deserializer = serde_json::Deserializer::from_str(raw.get());
    deserializer.disable_recursion_limit();
    let value = Value::deserialize(serde_stacker::Deserializer::new(&mut deserializer))
        .map_err(|error| error.to_string())?;
    deserializer.end().map_err(|error| error.to_string())?;
    Ok(value)
}

fn insert_optional<T: Serialize>(
    object: &mut Map<String, Value>,
    key: &str,
    value: Option<T>,
) -> Result<(), String> {
    if let Some(value) = value {
        object.insert(
            key.to_string(),
            serde_json::to_value(value).map_err(|error| error.to_string())?,
        );
    }
    Ok(())
}

fn compaction_reason(reason: pi_session::CompactionReason) -> &'static str {
    match reason {
        pi_session::CompactionReason::Manual => "manual",
        pi_session::CompactionReason::Threshold => "threshold",
        pi_session::CompactionReason::Overflow => "overflow",
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use pi_core::{
        AssistantMessage, AssistantStreamId, AssistantStreamView, TextContent, ToolCall, Usage,
    };
    use pi_session::SessionStore;
    use pi_test_support::raw_json_value as raw_fixture;

    use super::*;

    fn assistant(content: Vec<ContentBlock>, stop_reason: StopReason) -> AssistantMessage {
        AssistantMessage {
            duration_ms: None,
            thinking_level: None,
            content,
            api: "test".to_string(),
            provider: "test".into(),
            model: "model".into(),
            provider_thinking_level: None,
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage {
                input: 1,
                output: 2,
                total_tokens: 3,
                ..Usage::default()
            },
            stop_reason,
            error_message: None,
            deferred: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp_ms: 1,
        }
    }

    struct FixedStream(AssistantMessage);

    impl AssistantStreamView for FixedStream {
        fn snapshot(&self) -> Option<AssistantMessage> {
            Some(self.0.clone())
        }
    }

    fn stream(message: AssistantMessage) -> AssistantStream {
        AssistantStream::new(
            AssistantStreamId::new("test-stream"),
            Arc::new(FixedStream(message)),
        )
    }

    #[test]
    fn turn_end_serializes_both_message_roles() {
        let tool = serde_json::from_value(json!({"toolCallId":"call","toolName":"fixture","content":[],"isError":false,"timestamp":1})).unwrap();
        let value = agent_event_json(AgentEvent::TurnEnd {
            message: Arc::new(assistant(vec![], StopReason::ToolUse)),
            tool_results: vec![tool],
        })
        .unwrap()
        .unwrap();
        assert_eq!(value["message"]["role"], "assistant");
        assert_eq!(value["toolResults"][0]["role"], "toolResult");
    }

    #[test]
    fn header_uses_coding_agent_v3_wire() {
        let mut header = SessionHeader::new("session");
        header.created_at = 1_735_689_600_000;
        header.parent_session_id = Some("parent-id".to_string());
        header
            .set_wire_field_value("cwd", Some(&PathBuf::from("/tmp/project")))
            .unwrap();
        let value = session_header_json(&header).unwrap();

        assert_eq!(value["type"], "session");
        assert_eq!(value["version"], 3);
        assert_eq!(value["timestamp"], "2025-01-01T00:00:00Z");
        assert_eq!(value["cwd"], "/tmp/project");
        assert!(value.get("parentSession").is_none());
        assert!(value.get("kind").is_none());
    }

    #[test]
    fn message_updates_are_delta_only_and_recover_constant_tool_fields() {
        let text = assistant(
            vec![ContentBlock::Text(TextContent::new("hello"))],
            StopReason::Stop,
        );
        assert_eq!(
            agent_event_json(AgentEvent::MessageUpdate {
                stream: stream(text),
                update: Arc::new(StreamEvent::TextDelta {
                    content_index: 0,
                    delta: "lo".to_string(),
                }),
            })
            .unwrap(),
            Some(json!({
                "type":"message_update",
                "usage":{"input":1,"output":2,"cacheRead":0,"cacheWrite":0,"totalTokens":3,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}},
                "assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"lo"},
            }))
        );

        let tool = assistant(
            vec![ContentBlock::ToolCall(ToolCall::new(
                "call-1",
                "read",
                raw_fixture(&json!({"path":"README.md"})),
            ))],
            StopReason::ToolUse,
        );
        let value = agent_event_json(AgentEvent::MessageUpdate {
            stream: stream(tool),
            update: Arc::new(StreamEvent::ToolCallStart {
                content_index: 0,
                id: "call-1".into(),
                name: "read".to_string(),
            }),
        })
        .unwrap()
        .unwrap();
        assert_eq!(value["assistantMessageEvent"]["type"], "toolcall_start");
        assert_eq!(value["assistantMessageEvent"]["id"], "call-1");
        assert_eq!(value["assistantMessageEvent"]["toolName"], "read");
        assert!(value.get("message").is_none());
    }

    #[test]
    fn toolcall_end_preserves_the_tagged_content_block_and_metadata() {
        let mut call = ToolCall::new(
            "call-1",
            "write",
            raw_fixture(&json!({"path":"a.txt","content":""})),
        );
        call.namespace = Some("files".to_string());
        call.thought_signature = Some("signature".to_string());
        let value = agent_event_json(AgentEvent::MessageUpdate {
            stream: stream(assistant(
                vec![ContentBlock::ToolCall(call)],
                StopReason::ToolUse,
            )),
            update: Arc::new(StreamEvent::ToolCallEnd {
                content_index: 0,
                thought_signature: Some("signature".to_string()),
            }),
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            value["assistantMessageEvent"],
            json!({
                "type":"toolcall_end", "contentIndex":0,
                "toolCall": {
                    "type":"toolCall", "id":"call-1", "name":"write",
                    "arguments":{"path":"a.txt","content":""},
                    "namespace":"files", "thoughtSignature":"signature",
                },
            })
        );
        assert!(value.get("message").is_none());
    }

    #[test]
    fn tool_updates_keep_args_content_and_details() {
        let value = agent_event_json(AgentEvent::ToolExecutionUpdate {
            tool_call_id: "call-1".into(),
            tool_name: "bash".to_string(),
            args: raw_fixture(&json!({"command":"pwd"})),
            partial_result: ToolResult {
                structured_content: None,
                content: vec![ContentBlock::Text(TextContent::new("/tmp"))],
                details: Some(raw_fixture(&json!({"fullOutputPath":null}))),
                usage: None,
                added_tool_names: None,
                is_error: false,
                terminate: false,
            },
        })
        .unwrap()
        .unwrap();

        assert_eq!(value["args"], json!({"command":"pwd"}));
        assert_eq!(value["partialResult"]["content"][0]["text"], "/tmp");
        assert_eq!(
            value["partialResult"]["details"],
            json!({"fullOutputPath":null})
        );
        assert!(value["partialResult"].get("isError").is_none());
        assert!(value["partialResult"].get("terminate").is_none());
        assert!(value["partialResult"].get("usage").is_none());
    }

    #[test]
    fn session_entry_wire_keeps_v3_tree_identity_and_iso_timestamp() {
        let directory = tempfile::tempdir().unwrap();
        let log = SessionStore::create(
            directory.path().join("session.jsonl"),
            SessionHeader::new("session"),
        )
        .unwrap();
        let message: AgentMessage = serde_json::from_value(json!({
            "role": "user",
            "content": [{"type": "text", "text": "hello"}],
            "timestamp": 1
        }))
        .unwrap();
        let record = log
            .append_session_record(SessionEntry::message(message))
            .unwrap();
        let document = log.load().unwrap();

        let value = session_entry_json(&record, &document).unwrap();

        assert_eq!(value["type"], "message");
        assert_eq!(value["id"], record.id);
        assert_eq!(value["parentId"], Value::Null);
        assert!(value["timestamp"].as_str().unwrap().contains('T'));
        assert!(value.get("seq").is_none());
        assert!(value.get("entry").is_none());
    }
}
