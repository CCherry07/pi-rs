//! Nested tool call extraction & presentation matching `Andy8647/pi-tidy`
//! (`tools/nested-calls.ts` + `tools/nested-body.ts`).

use std::collections::HashMap;

use pi_plugin::{
    FrameStyle, Presentation, PresentationIconSet, SemanticColor, ToolPresentationContext,
    ViewBlock, ViewLine, ViewSpan, ViewStyle,
};
use serde_json::{Map, Value};

use crate::colors::{tool_border_color, tool_identity_color};
use crate::config::{TidyConfig, TidyStyle};
use crate::diff_context::trim_diff_context;
use crate::icons::{shorten_path, tool_kind_icon};

/// Completion status of a single nested call inside a program tool (`codemode`, `fabric_exec`, etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NestedStatus {
    Running,
    Ok,
    Error,
    Cancelled,
}

impl NestedStatus {
    pub const fn failed(self) -> bool {
        matches!(self, Self::Error | Self::Cancelled)
    }
}

/// Normalized representation of one nested tool invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct NestedCall {
    pub id: Option<String>,
    pub name: String,
    pub status: NestedStatus,
    pub args: Option<Value>,
    pub raw_args: Option<String>,
    pub duration_ms: Option<f64>,
    pub error: Option<String>,
    pub output: Option<String>,
    pub diff: Option<String>,
    pub cost: Option<f64>,
}

/// All nested calls recorded by a parent tool result.
#[derive(Debug, Clone, PartialEq)]
pub struct NestedRun {
    pub calls: Vec<NestedCall>,
    pub omitted: usize,
}

/// Extracts a [`NestedRun`] from a tool's `render_result` (reading `details.audits` or `details.calls`
/// and merging full arguments from host `nestedCalls` when present).
pub fn nested_run_of(render_result: Option<&Value>) -> Option<NestedRun> {
    let result = render_result?.as_object()?;
    let details = result.get("details").and_then(Value::as_object)?;
    if let Some(audits) = details.get("audits").and_then(Value::as_array) {
        return Some(NestedRun {
            calls: from_audits(audits),
            omitted: omitted_count(details),
        });
    }
    if let Some(calls) = details.get("calls").and_then(Value::as_array) {
        let host_map = extract_host_args(result);
        return Some(NestedRun {
            calls: from_calls(calls, &host_map),
            omitted: 0,
        });
    }
    None
}

/// Collects all nested call IDs from `details.calls` and `nestedCalls.calls`.
pub fn nested_call_ids(render_result: Option<&Value>) -> Vec<String> {
    let Some(result) = render_result.and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for list in [
        result
            .get("details")
            .and_then(Value::as_object)
            .and_then(|d| d.get("calls"))
            .and_then(Value::as_array),
        result
            .get("nestedCalls")
            .and_then(Value::as_object)
            .and_then(|n| n.get("calls"))
            .and_then(Value::as_array),
    ]
    .into_iter()
    .flatten()
    {
        for entry in list {
            if let Some(id) = entry
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                && !ids.iter().any(|existing| existing == id)
            {
                ids.push(id.to_string());
            }
        }
    }
    ids
}

fn extract_host_args(result: &Map<String, Value>) -> HashMap<String, Value> {
    let mut map = HashMap::new();
    let Some(calls) = result
        .get("nestedCalls")
        .and_then(Value::as_object)
        .and_then(|n| n.get("calls"))
        .and_then(Value::as_array)
    else {
        return map;
    };
    for entry in calls {
        if let Some(obj) = entry.as_object()
            && let Some(id) = obj
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            && let Some(args) = obj.get("arguments").filter(|v| v.is_object())
        {
            map.insert(id.to_string(), args.clone());
        }
    }
    map
}

fn parse_status(value: Option<&Value>) -> NestedStatus {
    match value.and_then(Value::as_str) {
        Some("error") => NestedStatus::Error,
        Some("cancelled") => NestedStatus::Cancelled,
        Some("running") => NestedStatus::Running,
        _ => NestedStatus::Ok,
    }
}

fn strip_bash_trailer(name: &str, error: &str) -> String {
    if name != "bash" {
        return error.to_string();
    }
    let trimmed = error.trim_end();
    if let Some(idx) = trimmed
        .rfind("Command exited with code ")
        .or_else(|| trimmed.rfind("Command terminated"))
    {
        let before = trimmed[..idx].trim_end();
        if !before.is_empty() {
            return before.to_string();
        }
    }
    error.to_string()
}

fn recover_clipped_json_args(raw: &str) -> Option<Value> {
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) {
        return Some(Value::Object(map));
    }
    for key in [
        "command",
        "file_path",
        "filePath",
        "path",
        "pattern",
        "url",
        "query",
    ] {
        let needle = format!("\"{key}\"");
        let Some(pos) = raw.find(&needle) else {
            continue;
        };
        let after = raw[pos + needle.len()..].trim_start();
        let Some(after) = after.strip_prefix(':') else {
            continue;
        };
        let after = after.trim_start();
        let Some(after) = after.strip_prefix('"') else {
            continue;
        };
        // Read up to closing unescaped quote or end of clipped string.
        let mut end = 0usize;
        let bytes = after.as_bytes();
        while end < bytes.len() {
            if bytes[end] == b'\\' {
                end = (end + 2).min(bytes.len());
                continue;
            }
            if bytes[end] == b'"' {
                break;
            }
            end += 1;
        }
        let mut fragment = after[..end].trim_end_matches("...").trim_end_matches('\\');
        if fragment.ends_with('\\') {
            fragment = fragment.trim_end_matches('\\');
        }
        if let Ok(Value::String(decoded)) =
            serde_json::from_str::<Value>(&format!("\"{fragment}\""))
        {
            let mut map = Map::new();
            map.insert(key.to_string(), Value::String(decoded));
            return Some(Value::Object(map));
        }
    }
    None
}

fn from_calls(list: &[Value], host: &HashMap<String, Value>) -> Vec<NestedCall> {
    let mut out = Vec::with_capacity(list.len());
    for entry in list {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(name) = obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let hosted = id.as_deref().and_then(|cid| host.get(cid)).cloned();
        let (args, raw_args) = if let Some(h) = hosted {
            (Some(h), None)
        } else {
            match obj.get("args") {
                Some(v @ Value::Object(_)) => (Some(v.clone()), None),
                Some(Value::String(s)) if !s.is_empty() => {
                    if let Some(parsed) = recover_clipped_json_args(s) {
                        (Some(parsed), None)
                    } else {
                        (None, Some(s.clone()))
                    }
                }
                _ => (None, None),
            }
        };
        let duration_ms = obj
            .get("durationMs")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0);
        let error = obj
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|e| strip_bash_trailer(name, e));
        let output = obj
            .get("output")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let diff = obj
            .get("diff")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let cost = obj
            .get("cost")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0);
        out.push(NestedCall {
            id,
            name: name.to_string(),
            status: parse_status(obj.get("status")),
            args,
            raw_args,
            duration_ms,
            error,
            output,
            diff,
            cost,
        });
    }
    out
}

fn is_routine_internal(audit: &Map<String, Value>) -> bool {
    if audit.get("ref").and_then(Value::as_str) != Some("native.load") {
        return false;
    }
    if audit
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return false;
    }
    if audit
        .get("result")
        .and_then(Value::as_object)
        .and_then(|r| r.get("isError"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return false;
    }
    audit.get("success").and_then(Value::as_bool) == Some(true)
}

fn from_audits(list: &[Value]) -> Vec<NestedCall> {
    let mut out = Vec::with_capacity(list.len());
    for entry in list {
        let Some(audit) = entry.as_object() else {
            continue;
        };
        if is_routine_internal(audit) {
            continue;
        }
        let Some(name) = audit
            .get("tool")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let started = audit.get("startedAt").and_then(Value::as_f64);
        let ended = audit.get("endedAt").and_then(Value::as_f64);
        let duration_ms = match (started, ended) {
            (Some(s), Some(e)) if s.is_finite() && e.is_finite() && e >= s => Some(e - s),
            _ => None,
        };
        let status = match audit.get("success").and_then(Value::as_bool) {
            Some(false) => NestedStatus::Error,
            Some(true) => NestedStatus::Ok,
            None => NestedStatus::Running,
        };
        let args = audit.get("args").filter(|v| v.is_object()).cloned();
        let error = audit
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|e| strip_bash_trailer(name, e));
        let result = audit.get("result").and_then(Value::as_object);
        let diff = result
            .and_then(|r| r.get("details"))
            .and_then(Value::as_object)
            .and_then(|d| d.get("diff"))
            .and_then(Value::as_str)
            .or_else(|| {
                audit
                    .get("preview")
                    .and_then(Value::as_object)
                    .and_then(|p| p.get("details"))
                    .and_then(Value::as_object)
                    .and_then(|d| d.get("diff"))
                    .and_then(Value::as_str)
            })
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let output = result
            .and_then(|r| r.get("output"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.push(NestedCall {
            id: None,
            name: name.to_string(),
            status,
            args,
            raw_args: None,
            duration_ms,
            error,
            output,
            diff,
            cost: None,
        });
    }
    out
}

fn omitted_count(details: &Map<String, Value>) -> usize {
    let Some(omitted) = details.get("omittedCalls").and_then(Value::as_object) else {
        return 0;
    };
    let count = omitted.get("count").and_then(Value::as_u64).unwrap_or(0);
    let internal = omitted.get("internal").and_then(Value::as_u64).unwrap_or(0);
    count.saturating_sub(internal) as usize
}

fn format_nested_duration(ms: Option<f64>) -> Option<String> {
    let ms = ms.filter(|v| v.is_finite() && *v >= 0.0)?;
    if ms < 1000.0 {
        Some(format!("{}ms", ms.round() as u64))
    } else {
        Some(format!("{:.1}s", ms / 1000.0))
    }
}

fn summarize_nested_args(call: &NestedCall) -> String {
    if let Some(raw) = &call.raw_args {
        return truncate_chars(raw.lines().next().unwrap_or(""), 60);
    }
    let Some(obj) = call.args.as_ref().and_then(Value::as_object) else {
        return String::new();
    };
    for key in [
        "command",
        "file_path",
        "filePath",
        "path",
        "pattern",
        "query",
        "url",
    ] {
        if let Some(val) = obj.get(key).and_then(Value::as_str) {
            let trimmed = val.lines().next().unwrap_or("").trim();
            if !trimmed.is_empty() {
                let shown = if matches!(key, "file_path" | "filePath" | "path") {
                    shorten_path(trimmed)
                } else {
                    trimmed.to_string()
                };
                return truncate_chars(&shown, 60);
            }
        }
    }
    String::new()
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    let mut chars = input.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn plural(n: usize, one: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {one}s")
    }
}

/// Builds the full semantic [`Presentation`] for a tool call that recorded nested calls (`codemode`,
/// `fabric_exec`, etc.), with collapsible `script` & `output` sections, aligned call rows, error
/// blocks, and nested diffs.
pub fn present_nested_tool(
    ctx: &ToolPresentationContext<'_>,
    run: &NestedRun,
    config: &TidyConfig,
    result_text: &str,
) -> Presentation {
    let ascii = ctx.preferences.icon_set == PresentationIconSet::Ascii;
    let icons = config.icons && !ascii;
    let border_color = tool_border_color(config, ctx.tool_name, ctx.is_partial(), ctx.is_error);

    let mut body: Vec<ViewBlock> = Vec::new();

    // 1. Compact `script` header line if the tool received code/script text.
    let script_source = ctx
        .args
        .get("code")
        .or_else(|| ctx.args.get("script"))
        .and_then(Value::as_str)
        .map(|s| s.trim_end())
        .filter(|s| !s.is_empty());
    if let Some(code) = script_source {
        let line_count = code.lines().count().max(1);
        let arrow = if ctx.expanded {
            if ascii { "v" } else { "▾" }
        } else if ascii {
            ">"
        } else {
            "▸"
        };
        body.push(ViewBlock::Line(ViewLine::new(vec![
            ViewSpan::styled(
                format!("{arrow} "),
                ViewStyle::semantic(SemanticColor::Accent),
            ),
            ViewSpan::styled(
                "script".to_string(),
                ViewStyle::semantic(SemanticColor::Muted),
            ),
            ViewSpan::styled(
                format!(
                    " {} {}",
                    if ascii { "|" } else { "·" },
                    plural(line_count, "line")
                ),
                ViewStyle::semantic(SemanticColor::Dim),
            ),
        ])));
        if ctx.expanded {
            body.push(ViewBlock::Code {
                code: code.to_string(),
                language: Some("javascript".to_string()),
                start_line: None,
                max_lines: None,
            });
        }
    }

    // 2. Aligned call rows + error/diff/output/cost sub-blocks.
    let name_width = run
        .calls
        .iter()
        .map(|c| c.name.len())
        .max()
        .unwrap_or(0)
        .min(14);
    let output_keep = config.bash_result_lines.max(1);

    for call in &run.calls {
        let (glyph, glyph_color) = match call.status {
            NestedStatus::Running => (if ascii { "..." } else { "…" }, SemanticColor::Warning),
            NestedStatus::Error => (if ascii { "x" } else { "✗" }, SemanticColor::Error),
            NestedStatus::Cancelled => (if ascii { "-" } else { "⊘" }, SemanticColor::Muted),
            NestedStatus::Ok => (if ascii { "+" } else { "✓" }, SemanticColor::Success),
        };
        let mut row_spans = vec![ViewSpan::styled(
            format!("{glyph} "),
            ViewStyle::semantic(glyph_color),
        )];
        let tool_color = tool_identity_color(config, &call.name);
        let pad = " ".repeat(name_width.saturating_sub(call.name.len()));
        if icons {
            row_spans.push(ViewSpan::styled(
                format!("{} {}{pad}", tool_kind_icon(&call.name), call.name),
                ViewStyle::fg(tool_color),
            ));
        } else {
            row_spans.push(ViewSpan::styled(
                format!("{}{pad}", call.name),
                ViewStyle::fg(tool_color),
            ));
        }
        let args_str = summarize_nested_args(call);
        if !args_str.is_empty() {
            row_spans.push(ViewSpan::raw(" "));
            row_spans.push(ViewSpan::styled(
                args_str,
                ViewStyle::semantic(SemanticColor::Muted),
            ));
        }
        if let Some(dur) = format_nested_duration(call.duration_ms) {
            row_spans.push(ViewSpan::raw("  "));
            row_spans.push(ViewSpan::styled(
                dur,
                ViewStyle::semantic(SemanticColor::Dim),
            ));
        }
        if let Some(cost) = call.cost {
            row_spans.push(ViewSpan::styled(
                format!("  ${cost:.4}"),
                ViewStyle::semantic(SemanticColor::Dim),
            ));
        }
        body.push(ViewBlock::Line(ViewLine::new(row_spans)));

        if call.status.failed()
            && let Some(err) = &call.error
        {
            for line in err.lines() {
                body.push(ViewBlock::Line(ViewLine::new(vec![
                    ViewSpan::raw("    "),
                    ViewSpan::styled(line.to_string(), ViewStyle::semantic(SemanticColor::Error)),
                ])));
            }
        }
        if let Some(diff) = &call.diff {
            let trimmed = trim_diff_context(diff, config.diff_context);
            let file_path = call
                .args
                .as_ref()
                .and_then(Value::as_object)
                .and_then(|o| o.get("path").or_else(|| o.get("file_path")))
                .and_then(Value::as_str)
                .map(str::to_string);
            body.push(ViewBlock::Diff {
                diff: trimmed,
                first_changed_line: None,
                file_path,
                max_lines: Some(config.diff_lines.max(1)),
                context_lines: Some(config.diff_context),
                split: Some(config.split_diff),
                split_min_width: Some(config.split_diff_min_width),
                show_expand_hint: Some(false),
            });
        }
        if call.status != NestedStatus::Error
            && !matches!(call.name.as_str(), "edit" | "hashline_edit" | "write")
            && let Some(out) = &call.output
        {
            let lines: Vec<&str> = out.trim_end().split('\n').collect();
            for line in lines.iter().take(output_keep) {
                body.push(ViewBlock::Line(ViewLine::new(vec![
                    ViewSpan::raw("  "),
                    ViewSpan::styled(
                        (*line).to_string(),
                        ViewStyle::semantic(SemanticColor::ToolOutput),
                    ),
                ])));
            }
            if lines.len() > output_keep {
                body.push(ViewBlock::Line(ViewLine::new(vec![
                    ViewSpan::raw("  "),
                    ViewSpan::styled(
                        format!(
                            "{} {}",
                            if ascii { "..." } else { "…" },
                            plural(lines.len() - output_keep, "more line")
                        ),
                        ViewStyle::semantic(SemanticColor::Dim),
                    ),
                ])));
            }
        }
    }

    if run.omitted > 0 {
        body.push(ViewBlock::Line(ViewLine::new(vec![ViewSpan::styled(
            format!(
                "  {} {} omitted",
                if ascii { "..." } else { "…" },
                plural(run.omitted, "call")
            ),
            ViewStyle::semantic(SemanticColor::Dim),
        )])));
    }

    // 3. `output` summary/body when the parent tool returned text.
    let trimmed_result = result_text.trim();
    if !trimmed_result.is_empty() {
        let out_lines = trimmed_result.lines().count().max(1);
        let arrow = if ctx.expanded {
            if ascii { "v" } else { "▾" }
        } else if ascii {
            ">"
        } else {
            "▸"
        };
        body.push(ViewBlock::Line(ViewLine::new(vec![
            ViewSpan::styled(
                format!("{arrow} "),
                ViewStyle::semantic(SemanticColor::Accent),
            ),
            ViewSpan::styled(
                "output".to_string(),
                ViewStyle::semantic(SemanticColor::Muted),
            ),
            ViewSpan::styled(
                format!(
                    " {} {}",
                    if ascii { "|" } else { "·" },
                    plural(out_lines, "line")
                ),
                ViewStyle::semantic(SemanticColor::Dim),
            ),
        ])));
        if ctx.expanded {
            body.push(ViewBlock::Paragraph {
                text: trimmed_result.to_string(),
                style: ViewStyle::semantic(SemanticColor::ToolOutput),
                max_lines: None,
                tail: false,
            });
        }
    }

    let total_calls = run.calls.len() + run.omitted;
    let sep = if ascii { " | " } else { " · " };
    let mut header_spans = Vec::new();
    if icons {
        header_spans.push(ViewSpan::styled(
            format!("{} ", tool_kind_icon(ctx.tool_name)),
            ViewStyle::fg(border_color.clone()),
        ));
    }
    header_spans.push(ViewSpan::styled(
        ctx.tool_name.to_string(),
        ViewStyle::fg(border_color.clone()),
    ));
    header_spans.push(ViewSpan::styled(
        format!("{sep}{}", plural(total_calls, "call")),
        ViewStyle::semantic(SemanticColor::Muted),
    ));
    if config.show_duration
        && let Some(dur) = format_nested_duration(ctx.duration_ms)
    {
        header_spans.push(ViewSpan::styled(
            format!("{sep}{dur}"),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }
    let frame = match config.style {
        TidyStyle::Frame => FrameStyle::Bordered {
            title: Some(ctx.tool_name.to_string()),
            color: border_color,
        },
        TidyStyle::Rail => FrameStyle::Rail {
            color: border_color,
        },
    };

    Presentation {
        frame,
        icon: None,
        header: ViewLine::new(header_spans),
        body,
        footer: None,
        collapsible: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_codemode_calls_recovers_clipped_json_and_strips_bash_trailer() {
        let res = json!({
            "details": {
                "calls": [
                    {
                        "id": "c1",
                        "name": "read",
                        "status": "ok",
                        "durationMs": 4.2,
                        "args": "{\"path\":\"src/lib.rs\",\"extra\":\"clipped..."
                    },
                    {
                        "id": "c2",
                        "name": "bash",
                        "status": "error",
                        "durationMs": 1200.0,
                        "args": {"command": "cargo test"},
                        "error": "test failed\n\nCommand exited with code 1"
                    }
                ]
            },
            "nestedCalls": {
                "calls": [
                    { "id": "c1", "arguments": { "path": "src/full.rs" } }
                ]
            }
        });
        let run = nested_run_of(Some(&res)).expect("nested run");
        assert_eq!(run.calls.len(), 2);
        // Host record overrides clipped args for matching id.
        assert_eq!(
            run.calls[0].args.as_ref().unwrap().get("path").unwrap(),
            "src/full.rs"
        );
        assert_eq!(run.calls[1].error.as_deref(), Some("test failed"));
        assert_eq!(nested_call_ids(Some(&res)), vec!["c1", "c2"]);
    }

    #[test]
    fn filters_routine_internal_audits_and_counts_omitted() {
        let res = json!({
            "details": {
                "audits": [
                    { "tool": "load", "ref": "native.load", "success": true },
                    { "tool": "grep", "success": true, "startedAt": 100.0, "endedAt": 150.0, "args": {"pattern": "foo"} }
                ],
                "omittedCalls": { "count": 5, "internal": 2 }
            }
        });
        let run = nested_run_of(Some(&res)).expect("audits run");
        assert_eq!(run.calls.len(), 1);
        assert_eq!(run.calls[0].name, "grep");
        assert_eq!(run.calls[0].duration_ms, Some(50.0));
        assert_eq!(run.omitted, 3);
    }
}
