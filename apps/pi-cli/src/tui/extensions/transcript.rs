//! Semantic transcript projection for plugin render and presenter callbacks.
use super::super::{App, ShellState, ToolState, TranscriptItem};
use pi_plugin::UiTranscriptItem;
use serde_json::json;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

pub(in crate::tui) fn snapshot(app: &App) -> Vec<UiTranscriptItem> {
    let preferences = app.ui_settings.presentation_preferences();
    let expand_hint = app.expand_key_hint();
    let transcript_width = usize::from(app.last_transcript_area.get().width).max(40);

    app.transcript
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let expanded = app.item_expanded(index);
            let payload = match item {
                TranscriptItem::User(text) => {
                    json!({ "kind": "user", "text": text, "streaming": false })
                }
                TranscriptItem::Assistant {
                    text,
                    thinking,
                    streaming,
                    error,
                    ..
                } => json!({
                    "kind": "assistant",
                    "text": text,
                    "thinking": thinking,
                    "streaming": streaming,
                    "error": error,
                }),
                TranscriptItem::Custom {
                    entry,
                    fallback,
                    message,
                } => {
                    let custom_type = entry
                        .get("customType")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("custom");
                    let base_presentation = if *message
                        && app.presenters.has_message_presenter(custom_type)
                    {
                        app.presenters
                            .present_custom_message(&pi_plugin::MessagePresentationContext {
                                custom_type,
                                entry,
                                fallback,
                                expanded,
                                expand_hint: &expand_hint,
                                width: transcript_width,
                                activities: &app.activities,
                                preferences,
                            })
                    } else {
                        None
                    };
                    json!({
                        "kind": if *message { "customMessage" } else { "customEntry" },
                        "entry": entry,
                        "customType": custom_type,
                        "fallback": fallback,
                        "expanded": expanded,
                        "expandHint": expand_hint,
                        "preferences": preferences,
                        "basePresentation": base_presentation,
                    })
                }
                TranscriptItem::Tool {
                    id,
                    name,
                    detail,
                    input,
                    output,
                    render_result,
                    state,
                } => {
                    let args = input
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                        .unwrap_or_else(|| json!({}));
                    let is_pending = matches!(state, ToolState::Pending);
                    let is_running = matches!(state, ToolState::Running);
                    let is_error = matches!(state, ToolState::Failed(_));
                    let error_message = match state {
                        ToolState::Failed(msg) => Some(msg.as_str()),
                        _ => None,
                    };
                    let duration_ms = render_result
                        .as_ref()
                        .and_then(|r| r.get("durationMs"))
                        .and_then(serde_json::Value::as_f64);
                    let preview = app
                        .tool_edit_previews
                        .get(id)
                        .and_then(|entry| entry.preview.as_ref())
                        .map(|res| match res {
                            Ok(diff) => json!({ "diff": diff }),
                            Err(err) => json!({ "error": err }),
                        });
                    let base_presentation = if app.presenters.has_tool_presenter(name) {
                        app.presenters
                            .present_tool(&pi_plugin::ToolPresentationContext {
                                tool_call_id: id,
                                tool_name: name,
                                args: &args,
                                fallback_detail: detail.as_deref(),
                                fallback_output: output.as_deref(),
                                render_result: render_result.as_ref(),
                                preview: preview.as_ref(),
                                is_pending,
                                is_running,
                                is_error,
                                error_message,
                                duration_ms,
                                cwd: &app.cwd,
                                expanded,
                                expand_hint: &expand_hint,
                                width: transcript_width,
                                activities: &app.activities,
                                preferences,
                            })
                    } else {
                        None
                    };
                    let activity = pi_plugin::ActivityLookup::by_tool_call(&app.activities, id);
                    json!({
                        "kind": "tool",
                        "toolCallId": id.as_str(),
                        "name": name,
                        "args": args,
                        "fallbackDetail": detail,
                        "fallbackOutput": output,
                        "result": render_result,
                        "preview": preview,
                        "executionStarted": !is_pending,
                        "argsComplete": !is_pending || app.streaming_assistant.is_none(),
                        "isPending": is_pending,
                        "isRunning": is_running,
                        "isPartial": is_pending || is_running,
                        "isError": is_error,
                        "errorMessage": error_message,
                        "durationMs": duration_ms,
                        "cwd": app.cwd,
                        "expanded": expanded,
                        "expandHint": expand_hint,
                        "preferences": preferences,
                        "activity": activity,
                        "basePresentation": base_presentation,
                    })
                }
                TranscriptItem::Shell {
                    command,
                    output,
                    state,
                    ..
                } => json!({
                    "kind": "tool",
                    "toolCallId": format!("shell-{index}"),
                    "name": "bash",
                    "args": { "command": command },
                    "result": { "content": [{ "type": "text", "text": output }] },
                    "executionStarted": true,
                    "argsComplete": true,
                    "isPartial": matches!(state, ShellState::Running),
                    "isError": matches!(state, ShellState::Failed(_) | ShellState::Finished { exit_code: Some(1..), .. }),
                    "cwd": app.cwd,
                    "expanded": expanded,
                    "expandHint": expand_hint,
                    "preferences": preferences,
                }),
                TranscriptItem::CompactionSummary {
                    tokens_before,
                    summary,
                } => json!({
                    "kind": "compaction",
                    "tokensBefore": tokens_before,
                    "summary": summary,
                }),
                TranscriptItem::BranchSummary { summary } => json!({
                    "kind": "branchSummary",
                    "summary": summary,
                }),
                TranscriptItem::SkillInvocation { name, content } => json!({
                    "kind": "skill",
                    "name": name,
                    "content": content,
                }),
                TranscriptItem::Notice(_) => return None,
            };
            let mut hash = std::hash::DefaultHasher::new();
            payload.to_string().hash(&mut hash);
            let fingerprint = format!("{:016x}", hash.finish());
            let payload = Arc::from(
                serde_json::value::to_raw_value(&payload)
                    .expect("transcript payload serializes as raw JSON"),
            );
            Some(UiTranscriptItem {
                index,
                fingerprint,
                payload,
            })
        })
        .collect()
}
