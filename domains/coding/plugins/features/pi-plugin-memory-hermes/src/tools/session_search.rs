//! `session_search` tool adapter over `SearchIndex` (Hermes 4-shape) and raw JSONL anchor search.

use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{ToolCallId, ToolExecutionMode, ToolResult, ToolSpec};
use pi_plugin::{Tool, ToolContext, ToolError, ToolUpdateSink};
use serde_json::{Value, json, value::RawValue};

use super::{cap_output, display_date, number, optional_string, store_error, tool_json, truncate};
use crate::config::{SessionSearchVariant, char_len};
use crate::index::{
    SearchIndex, SessionMessageView, SessionQuery, SessionQueryResult, anchor_search,
    parse_role_filter,
};
use crate::{parse_json, raw_json};

const SESSION_SEARCH_LEGACY_DESCRIPTION: &str = r#"Search, browse, read, and scroll across past Pi coding sessions using four retrieval shapes:

1. Browse (no query, no session_id): List recent sessions sorted newest-first with project, source, title, and message count.
2. Discovery (query): Full-text search across message content, tool call names, and tool call arguments, deduplicated by session lineage. Returns session_id and message_id/seq anchors.
3. Read (session_id): Read messages from a specific session chronologically with offset/limit pagination and optional role_filter.
4. Scroll (session_id + around_message_id): View a contextual window of messages before and after a specific message_id or seq number, with prev_anchor/next_anchor cursors.

Examples:
- {} -> browse recent sessions
- {"query": "database migration", "role_filter": "user,assistant,tool"} -> discover matching sessions
- {"session_id": "abc123", "limit": 20, "offset": 0} -> read a session transcript
- {"session_id": "abc123", "around_message_id": "msg-42", "window": 5} -> inspect context around a hit"#;

const SESSION_SEARCH_ANCHOR_DESCRIPTION: &str = r#"Search Pi session JSONL files in the opt-in anchor mode using a Markdown request.

This mode accepts only a markdown request. Supported scalar fields are from, to, cwd, and limit. Supported list sections are all, any, and exclude: all terms must match, any requires at least one listed term, and exclude removes matching ranges. It returns compact JSONL line-range anchors, not summaries or previews. Output is plain text: count, optional message, then anchors as path:startLine-endLine with a short reason.

Example:
from: 2026-05-14
to: 2026-05-15
cwd: /path/to/project
limit: 20

all:
- alpha

any:
- beta
- gamma

exclude:
- delta"#;

pub(super) struct SessionSearchTool {
    index: Arc<SearchIndex>,
    variant: SessionSearchVariant,
}

impl SessionSearchTool {
    pub(super) fn new(index: Arc<SearchIndex>, variant: SessionSearchVariant) -> Self {
        Self { index, variant }
    }
}

#[async_trait]
impl Tool for SessionSearchTool {
    fn spec(&self) -> ToolSpec {
        let (description, parameters, snippet, guidelines) = match self.variant {
            SessionSearchVariant::Legacy => (
                SESSION_SEARCH_LEGACY_DESCRIPTION.to_string(),
                json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Full-text search query (Discovery mode). Matches message content, tool names, and tool arguments." },
                        "session_id": { "type": "string", "description": "Session ID or unique prefix (Read mode; combine with around_message_id for Scroll mode)." },
                        "around_message_id": { "type": "string", "description": "Message ID or seq number to center the Scroll window around (requires session_id)." },
                        "window": { "type": "number", "description": "Messages before and after the anchor in Scroll mode (default: 5, min: 1, max: 20).", "minimum": 1, "maximum": 20 },
                        "role_filter": { "type": "string", "description": "Comma-separated roles to include: user, assistant, tool, system (optional)." },
                        "role": { "type": "string", "enum": ["user", "assistant", "tool", "system"], "description": "Single-role filter alias for role_filter (optional)." },
                        "project": { "type": "string", "description": "Filter by project name (optional)." },
                        "source": { "type": "string", "description": "Filter by session source, e.g. cli (optional)." },
                        "since": { "type": "string", "description": "Filter sessions/messages at or after this ISO-8601 timestamp (optional)." },
                        "offset": { "type": "number", "description": "Pagination offset for Browse or Read mode (default: 0).", "minimum": 0 },
                        "limit": { "type": "number", "description": "Maximum results to return (default: 10 for Browse/Discovery, 20 for Read; max: 20 for Discovery, 50 for Browse/Read).", "minimum": 1, "maximum": 50 },
                        "snippetChars": { "type": "number", "description": "Maximum characters per message snippet (default: 1200, max: 4000).", "minimum": 100, "maximum": 4000 }
                    },
                    "additionalProperties": false
                }),
                "Browse, search, read, and scroll past sessions",
                vec![
                    "Use session_search with query to discover relevant past sessions, then scroll around a hit with session_id + around_message_id.".to_string(),
                    "Call session_search with no arguments (or project/source filters) to browse recent sessions.".to_string(),
                ],
            ),
            SessionSearchVariant::Anchors => (
                SESSION_SEARCH_ANCHOR_DESCRIPTION.to_string(),
                json!({
                    "type": "object",
                    "properties": {
                        "markdown": { "type": "string", "description": "Markdown request with optional from/to/cwd/limit fields and all/any/exclude lists." }
                    },
                    "required": ["markdown"],
                    "additionalProperties": false
                }),
                "Search past session JSONL files for compact source anchors",
                vec![
                    "Use session_search with markdown only when the session search anchor mode is configured.".to_string(),
                    "Request source anchors, not summaries or previews.".to_string(),
                    "Use all for required terms, any for alternatives, and exclude for terms that must not appear in a returned range.".to_string(),
                ],
            ),
        };
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: "session_search".to_string(),
            label: "Session Search".to_string(),
            description,
            parameters: raw_json(&parameters),
            execution_mode: ToolExecutionMode::Sequential,
            prompt_snippet: Some(snippet.to_string()),
            prompt_guidelines: guidelines,
        }
    }

    async fn execute(
        &self,
        context: ToolContext,
        _tool_call_id: ToolCallId,
        input: Arc<RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        let input: Value =
            parse_json(&input).map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        if self.variant == SessionSearchVariant::Anchors {
            let Some(markdown) = input
                .get("markdown")
                .and_then(Value::as_str)
                .filter(|markdown| !markdown.trim().is_empty())
            else {
                return Ok(tool_json(
                    "markdown is required",
                    json!({"success":false,"message":"markdown is required"}),
                    false,
                ));
            };
            return anchor_search::execute(markdown, self.index.session_roots())
                .map_err(ToolError::Execution);
        }

        let stats = self.index.session_stats().map_err(store_error)?;
        if stats.total_sessions == 0 && stats.total_messages == 0 {
            return Ok(tool_json(
                "No sessions indexed yet. Run /memory-index-sessions to import past sessions.",
                json!({"success":false,"message":"No sessions indexed yet. Run /memory-index-sessions to import past sessions."}),
                false,
            ));
        }

        let role_filter_raw = optional_string(&input, "role_filter")
            .or_else(|| optional_string(&input, "roleFilter"))
            .or_else(|| optional_string(&input, "role"));
        let role_filter = match role_filter_raw.as_deref() {
            Some(raw) => match parse_role_filter(raw) {
                Ok(roles) => roles,
                Err(message) => {
                    return Ok(tool_json(
                        message.clone(),
                        json!({"success":false,"message":message}),
                        false,
                    ));
                }
            },
            None => Vec::new(),
        };

        let session_id =
            optional_string(&input, "session_id").or_else(|| optional_string(&input, "sessionId"));
        let around_message_id = optional_string(&input, "around_message_id")
            .or_else(|| optional_string(&input, "aroundMessageId"));
        let query = optional_string(&input, "query");
        let is_read_mode = session_id.is_some() && around_message_id.is_none();
        let default_limit = if is_read_mode { 20 } else { 10 };
        let max_limit = if session_id.is_none() && query.is_some() {
            20
        } else {
            50
        };
        let snippet_chars = number(&input, "snippetChars", 1_200, 100, 4_000);
        let request = SessionQuery {
            query,
            session_id,
            around_message_id,
            window: number(&input, "window", 5, 1, 20),
            role_filter,
            project: optional_string(&input, "project"),
            source: optional_string(&input, "source"),
            since: optional_string(&input, "since"),
            offset: number(&input, "offset", 0, 0, 100_000),
            limit: number(&input, "limit", default_limit, 1, max_limit),
            snippet_chars,
        };

        match self.index.query_sessions(&request).map_err(store_error)? {
            SessionQueryResult::NotFound { message } => Ok(tool_json(
                message.clone(),
                json!({"success":false,"message":message}),
                false,
            )),
            SessionQueryResult::Browse {
                total_sessions,
                offset,
                limit,
                sessions,
            } => {
                let text = if sessions.is_empty() {
                    "No matching sessions found.".to_string()
                } else {
                    let mut lines = vec![format!(
                        "Showing {} of {} sessions (offset {}, limit {}):",
                        sessions.len(),
                        total_sessions,
                        offset,
                        limit
                    )];
                    for session in &sessions {
                        let title = session
                            .title
                            .as_deref()
                            .filter(|value| !value.is_empty())
                            .unwrap_or("(untitled)");
                        let parent_note = session
                            .parent_session_id
                            .as_deref()
                            .map(|parent| format!(" | parent: {parent}"))
                            .unwrap_or_default();
                        lines.push(format!(
                            "- `{}` | {} | {} | {} | {} msgs{}\n  {}",
                            session.session_id,
                            display_date(&session.started_at),
                            session.project,
                            session.source,
                            session.message_count,
                            parent_note,
                            title
                        ));
                    }
                    lines.push(
                        "\nUse session_search(session_id=\"...\") to read a session or session_search(query=\"...\") to search across sessions."
                            .to_string(),
                    );
                    lines.join("\n")
                };
                let (text, output_truncated) = cap_output(text, 50 * 1024);
                let session_rows = sessions
                    .iter()
                    .map(|session| {
                        json!({
                            "session_id": session.session_id,
                            "project": session.project,
                            "source": session.source,
                            "parent_session_id": session.parent_session_id,
                            "title": session.title,
                            "started_at": session.started_at,
                            "message_count": session.message_count,
                        })
                    })
                    .collect::<Vec<_>>();
                Ok(tool_json(
                    text.clone(),
                    json!({
                        "success": true,
                        "mode": "browse",
                        "count": sessions.len(),
                        "total": total_sessions,
                        "offset": offset,
                        "limit": limit,
                        "sessions": session_rows,
                        "outputChars": char_len(&text),
                        "outputTruncated": output_truncated,
                    }),
                    false,
                ))
            }
            SessionQueryResult::Discovery {
                query,
                hits,
                deduplicated_sessions,
            } => {
                let mut truncated_count = 0;
                let text = if hits.is_empty() {
                    "No results found. Try a different search term or broader query.".to_string()
                } else {
                    let dedup_note = if deduplicated_sessions > 0 {
                        format!(" ({deduplicated_sessions} additional lineage hits collapsed)")
                    } else {
                        String::new()
                    };
                    let mut blocks = vec![format!(
                        "Found {} results for \"{query}\"{dedup_note}:",
                        hits.len()
                    )];
                    for hit in &hits {
                        let (snippet, truncated) = truncate(&hit.snippet, snippet_chars);
                        truncated_count += usize::from(truncated);
                        let lineage_note = if hit.match_count_in_lineage > 1 {
                            format!(" | {} hits in lineage", hit.match_count_in_lineage)
                        } else {
                            String::new()
                        };
                        let tool_meta = format_tool_meta(
                            &hit.tool_calls,
                            hit.tool_name.as_deref(),
                            hit.tool_args.as_deref(),
                        );
                        blocks.push(format!(
                            "---\n📅 {} | 📁 {} | {} | session: `{}` | msg: `{}` (#{}){}{}\n{}",
                            display_date(&hit.timestamp),
                            hit.project,
                            role_badge(&hit.role, hit.tool_name.as_deref()),
                            hit.session_id,
                            hit.message_id,
                            hit.seq,
                            lineage_note,
                            tool_meta,
                            snippet
                        ));
                    }
                    blocks.push(
                        "Tip: Call session_search(session_id=\"...\", around_message_id=\"...\") to scroll context around any hit."
                            .to_string(),
                    );
                    blocks.join("\n\n")
                };
                let (text, output_truncated) = cap_output(text, 50 * 1024);
                let hit_rows = hits
                    .iter()
                    .map(|hit| {
                        json!({
                            "session_id": hit.session_id,
                            "message_id": hit.message_id,
                            "seq": hit.seq,
                            "project": hit.project,
                            "source": hit.source,
                            "role": hit.role,
                            "tool_name": hit.tool_name,
                            "tool_calls": hit.tool_calls,
                            "match_count_in_lineage": hit.match_count_in_lineage,
                            "timestamp": hit.timestamp,
                        })
                    })
                    .collect::<Vec<_>>();
                Ok(tool_json(
                    text.clone(),
                    json!({
                        "success": true,
                        "mode": "discovery",
                        "query": query,
                        "count": hits.len(),
                        "deduplicatedSessions": deduplicated_sessions,
                        "truncatedCount": truncated_count,
                        "snippetChars": snippet_chars,
                        "hits": hit_rows,
                        "outputChars": char_len(&text),
                        "outputTruncated": output_truncated,
                    }),
                    false,
                ))
            }
            SessionQueryResult::Read {
                session,
                total_messages,
                offset,
                limit,
                messages,
            } => {
                let mut truncated_count = 0;
                let mut blocks = vec![format!(
                    "Session `{}` ({}, {}, {} total matching messages; showing offset {}..{}):",
                    session.session_id,
                    session.project,
                    session.source,
                    total_messages,
                    offset,
                    offset + messages.len()
                )];
                if messages.is_empty() {
                    blocks.push("(no messages in this page)".to_string());
                } else {
                    for message in &messages {
                        let (formatted, truncated) = format_message_block(message, snippet_chars);
                        truncated_count += usize::from(truncated);
                        blocks.push(formatted);
                    }
                }
                let has_more = offset + messages.len() < total_messages;
                if has_more {
                    blocks.push(format!(
                        "More messages available: call session_search(session_id=\"{}\", offset={}, limit={}).",
                        session.session_id,
                        offset + messages.len(),
                        limit
                    ));
                }
                let text = blocks.join("\n\n");
                let (text, output_truncated) = cap_output(text, 50 * 1024);
                Ok(tool_json(
                    text.clone(),
                    json!({
                        "success": true,
                        "mode": "read",
                        "session_id": session.session_id,
                        "project": session.project,
                        "source": session.source,
                        "count": messages.len(),
                        "total": total_messages,
                        "offset": offset,
                        "limit": limit,
                        "hasMore": has_more,
                        "truncatedCount": truncated_count,
                        "snippetChars": snippet_chars,
                        "outputChars": char_len(&text),
                        "outputTruncated": output_truncated,
                    }),
                    false,
                ))
            }
            SessionQueryResult::Scroll {
                session,
                anchor_message_id,
                anchor_seq,
                window,
                messages,
                prev_anchor,
                next_anchor,
                has_before,
                has_after,
            } => {
                let mut truncated_count = 0;
                let mut blocks = vec![format!(
                    "Session `{}` ({}) — window ±{} around message `{}` (#{}):",
                    session.session_id, session.project, window, anchor_message_id, anchor_seq
                )];
                for message in &messages {
                    let (formatted, truncated) = format_message_block(message, snippet_chars);
                    truncated_count += usize::from(truncated);
                    blocks.push(formatted);
                }
                let mut nav = Vec::new();
                if let Some(prev) = &prev_anchor {
                    nav.push(format!("earlier: around_message_id=\"{prev}\""));
                }
                if let Some(next) = &next_anchor {
                    nav.push(format!("later: around_message_id=\"{next}\""));
                }
                if !nav.is_empty() {
                    blocks.push(format!("Scroll cursors: {}", nav.join(" | ")));
                }
                let text = blocks.join("\n\n");
                let (text, output_truncated) = cap_output(text, 50 * 1024);
                Ok(tool_json(
                    text.clone(),
                    json!({
                        "success": true,
                        "mode": "scroll",
                        "session_id": session.session_id,
                        "anchor_message_id": anchor_message_id,
                        "anchor_seq": anchor_seq,
                        "window": window,
                        "count": messages.len(),
                        "hasBefore": has_before,
                        "hasAfter": has_after,
                        "prev_anchor": prev_anchor,
                        "next_anchor": next_anchor,
                        "truncatedCount": truncated_count,
                        "snippetChars": snippet_chars,
                        "outputChars": char_len(&text),
                        "outputTruncated": output_truncated,
                    }),
                    false,
                ))
            }
        }
    }
}

fn format_message_block(message: &SessionMessageView, snippet_chars: usize) -> (String, bool) {
    let (snippet, truncated) = truncate(&message.snippet, snippet_chars);
    let anchor_tag = if message.is_anchor { " [ANCHOR]" } else { "" };
    let tool_meta = format_tool_meta(
        &message.tool_calls,
        message.tool_name.as_deref(),
        message.tool_args.as_deref(),
    );
    (
        format!(
            "---\n#{} `{}` | 📅 {} | {}{}{}\n{}",
            message.seq,
            message.id,
            display_date(&message.timestamp),
            role_badge(&message.role, message.tool_name.as_deref()),
            anchor_tag,
            tool_meta,
            snippet
        ),
        truncated,
    )
}

fn role_badge(role: &str, tool_name: Option<&str>) -> String {
    match role {
        "user" => "👤 User".to_string(),
        "assistant" => "🤖 Assistant".to_string(),
        "tool" => match tool_name {
            Some(name) => format!("🔧 Tool ({name})"),
            None => "🔧 Tool".to_string(),
        },
        "system" => "⚙️ System".to_string(),
        other => other.to_string(),
    }
}

fn format_tool_meta(
    tool_calls: &[String],
    tool_name: Option<&str>,
    tool_args: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if !tool_calls.is_empty() {
        parts.push(format!("tools: {}", tool_calls.join(", ")));
    }
    if let Some(args) = tool_args.filter(|value| !value.trim().is_empty()) {
        let preview = if char_len(args) > 160 {
            format!("{}…", crate::config::char_prefix(args, 159))
        } else {
            args.to_string()
        };
        parts.push(format!("args: {preview}"));
    } else if let Some(name) = tool_name.filter(|value| !value.trim().is_empty())
        && tool_calls.is_empty()
    {
        parts.push(format!("tool: {name}"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" | {}", parts.join(" | "))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use pi_core::{AbortHandle, ToolCallId};
    use pi_plugin::{Tool, ToolContext, ToolUpdateSink};
    use serde_json::{Value, json};

    use super::SessionSearchTool;
    use crate::config::SessionSearchVariant;
    use crate::index::SearchIndex;
    use crate::raw_json;

    async fn call_tool(tool: &SessionSearchTool, args: Value) -> (String, Value) {
        let (_abort, signal) = AbortHandle::new();
        let ctx = ToolContext::standalone(signal);
        let result = tool
            .execute(
                ctx,
                ToolCallId::new("tc-test"),
                raw_json(&args),
                ToolUpdateSink::channel().0,
            )
            .await
            .expect("tool execute");
        let text = result
            .content
            .iter()
            .filter_map(|block| match block {
                pi_core::ContentBlock::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let details: Value = result
            .details
            .as_deref()
            .map(|raw| serde_json::from_str(raw.get()).expect("valid json details"))
            .unwrap_or(Value::Null);
        (text, details)
    }

    #[tokio::test]
    async fn session_search_tool_supports_all_four_shapes_and_preserves_anchor_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sessions_dir = dir.path().join("sessions");
        fs::create_dir_all(&sessions_dir).expect("mkdir sessions");
        let lines = [
            json!({"type":"session","id":"s-demo-1","timestamp":"2026-05-10T10:00:00Z","cwd":"/work/demo"}),
            json!({"type":"message","id":"m0","timestamp":"2026-05-10T10:00:01Z","message":{"role":"user","content":"Check deploy_alpha pipeline"}}),
            json!({"type":"message","id":"m1","timestamp":"2026-05-10T10:00:02Z","message":{"role":"assistant","content":[{"type":"text","text":"Inspecting config"},{"type":"toolCall","name":"read","arguments":{"path":"deploy_alpha.toml"}}]}}),
            json!({"type":"message","id":"m2","timestamp":"2026-05-10T10:00:03Z","message":{"role":"toolResult","toolName":"read","toolCallId":"tc-1","content":[{"type":"text","text":"timeout = 30"}]}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        fs::write(sessions_dir.join("demo.jsonl"), lines).expect("write session");

        let index = Arc::new(
            SearchIndex::new(dir.path().join("sessions.db"), vec![sessions_dir])
                .expect("create index"),
        );
        index.backfill_sessions(None).expect("backfill");

        let tool = SessionSearchTool::new(Arc::clone(&index), SessionSearchVariant::Legacy);

        // Browse (empty object)
        let (_, browse) = call_tool(&tool, json!({})).await;
        assert_eq!(browse["mode"], "browse");
        assert_eq!(browse["total"], 1);

        // Discovery across tool args
        let (_, discovery) = call_tool(&tool, json!({"query": "deploy_alpha.toml"})).await;
        assert_eq!(discovery["mode"], "discovery");
        assert_eq!(discovery["count"], 1);
        assert_eq!(discovery["hits"][0]["message_id"], "m1");

        // Read with role_filter=tool
        let (read_text, read_details) = call_tool(
            &tool,
            json!({"session_id": "s-demo-1", "role_filter": "tool"}),
        )
        .await;
        assert_eq!(read_details["mode"], "read");
        assert_eq!(read_details["total"], 1);
        assert!(read_text.contains("timeout = 30"));

        // Scroll around m1
        let (scroll_text, scroll_details) = call_tool(
            &tool,
            json!({"session_id": "s-demo-1", "around_message_id": "m1", "window": 1}),
        )
        .await;
        assert_eq!(scroll_details["mode"], "scroll");
        assert_eq!(scroll_details["count"], 3);
        assert!(scroll_text.contains("[ANCHOR]"));

        // Invalid role_filter returns friendly error
        let (_, invalid) = call_tool(&tool, json!({"role_filter": "bogus"})).await;
        assert_eq!(invalid["success"], false);

        // Anchor variant remains isolated and functional
        let anchor_tool = SessionSearchTool::new(index, SessionSearchVariant::Anchors);
        let (anchor_text, _) =
            call_tool(&anchor_tool, json!({"markdown": "all:\n- deploy_alpha"})).await;
        assert!(anchor_text.contains("demo.jsonl:"));
    }
}
