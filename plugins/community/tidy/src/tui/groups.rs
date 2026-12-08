//! Three-level collapsible tool and thinking groups matching `Andy8647/pi-tidy`
//! (`tools/tool-groups.ts`, `tools/tool-lines.ts`, `tools/tool-group-view.ts`).
//!
//! Levels:
//! - **Level 0 (folded)**: `▸ N calls · <icon> bash×3  <icon> read×1 · 󰧑 M thoughts · K failed · 1.2s`
//!   (reveals a live row under `│` only for calls/jobs running ≥ 1000ms or actively streaming thinking)
//! - **Level 1 (open)**: `▾ N calls · ...` with aligned `│` rows for every tool call and carrier
//!   thinking run (`groupOpen`, `toolRowLines`, `highlightBash`, silent-failure dimming, nested calls,
//!   background jobs).
//! - **Level 2 (expanded item)**: keeps the row with a `├─` tick on the rail and hangs the tool's
//!   unframed body (or expanded thinking markdown) indented under its argument column.

use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use pi_core::ToolCallId;
use pi_plugin::ratatui::style::{Modifier, Style};
use pi_plugin::ratatui::text::{Line, Span};
use pi_plugin::ratatui::{
    AttachmentTransform, MarkdownOpts, RenderedBlock, ThemeToken, TranscriptAssistantSegment,
    TranscriptEntry, TranscriptEntryKind, TranscriptToolState, TuiHost, TuiHoverBand, TuiLayoutEnv,
    TuiSpot, TuiTheme,
};
use pi_plugin::{ActivityLookup, ActivitySnapshot, ActivityStatus, PresentationIconSet};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::bash_highlight::highlight_bash_spans;
use crate::config::{TidyConfig, TidyStyle};
use crate::icons::{THOUGHT_ICON, tool_kind_icon};
use crate::nested_calls::{NestedRun, nested_run_of};

use super::chrome::{
    ACTION_GROUP_HEADER, ACTION_GROUP_THOUGHT_ROW, ACTION_GROUP_TOOL_ROW, ACTION_NESTED_FOLD_ROW,
    TidyFrameOptions, clip_spans_to_width, hover_band_line, is_spot_hovered, line_width, make_spot,
    render_tidy_frame_lines, spans_width, trim_blank_line_edges_with_offset,
};
use super::state::TidyUiState;
use super::turns::{AnchoredDelegateNotice, render_anchored_notice_rows};

/// How long a running tool or job must run before surfacing a row under a folded summary.
pub(crate) const RUNNING_ROW_DELAY_MS: u64 = 1_000;
/// How long a thinking run counts as live after its latest token growth.
pub(crate) const THOUGHT_LIVE_MS: u64 = 1_500;
/// Minimum interval between sliding-tail preview updates while thinking streams.
pub(crate) const THOUGHT_TICK_MS: u64 = 300;

const NAME_COLUMN_MIN: usize = 6;
const NAME_COLUMN_MAX: usize = 14;
const MIN_ARG_CELLS: usize = 12;
const THOUGHT_PREVIEW_CELLS: usize = 56;
const GUTTER_CELLS: usize = 2;
const SPINNER_FRAMES: [&str; 4] = ["◐", "◓", "◑", "◒"];
const ASCII_SPINNER_FRAMES: [&str; 4] = ["|", "/", "-", "\\"];

/// Role of an assistant transcript item for group segmentation (TS `AssistantRole`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssistantRole {
    Boundary,
    Carrier,
    Plain,
}

/// Classifies an assistant message matching TS `classifyAssistant`.
pub(crate) fn classify_assistant(
    entry: &TranscriptEntry,
    next_entry: Option<&TranscriptEntry>,
    group_has_members: bool,
) -> AssistantRole {
    let TranscriptEntryKind::Assistant {
        text,
        segments,
        streaming,
        error,
        ..
    } = &entry.kind
    else {
        return AssistantRole::Plain;
    };
    let has_text = !text.trim().is_empty()
        || segments
            .iter()
            .any(|seg| matches!(seg, TranscriptAssistantSegment::Text(t) if !t.trim().is_empty()));
    if has_text {
        return AssistantRole::Boundary;
    }
    if error.is_some() || entry.meta.stop_reason.as_deref() == Some("length") {
        return AssistantRole::Plain;
    }
    let has_tool_call = entry.meta.has_tool_calls
        || matches!(
            next_entry.map(|e| &e.kind),
            Some(TranscriptEntryKind::Tool { .. })
        );
    if has_tool_call || (*streaming && group_has_members) {
        return AssistantRole::Carrier;
    }
    AssistantRole::Plain
}

/// Merges consecutive thinking segments of an assistant item into logical runs (TS `thinkingRuns`).
pub(crate) fn thinking_runs(entry: &TranscriptEntry) -> Vec<String> {
    let TranscriptEntryKind::Assistant {
        thinking, segments, ..
    } = &entry.kind
    else {
        return Vec::new();
    };
    if segments.is_empty() {
        let trimmed = thinking.trim();
        return if trimmed.is_empty() {
            Vec::new()
        } else {
            vec![trimmed.to_string()]
        };
    }
    let mut runs = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for seg in segments {
        match seg {
            TranscriptAssistantSegment::Thinking(raw) => {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    current.push(trimmed);
                }
            }
            TranscriptAssistantSegment::Text(_) => {
                if !current.is_empty() {
                    runs.push(current.join("\n\n"));
                    current.clear();
                }
            }
        }
    }
    if !current.is_empty() {
        runs.push(current.join("\n\n"));
    }
    runs
}

/// Canonical kind name for summary counts (`mcp__<server>__*` -> `<server>`).
pub(crate) fn tool_kind_name(name: &str) -> &str {
    if let Some(rest) = name.strip_prefix("mcp__") {
        rest.split("__")
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("mcp")
    } else {
        name
    }
}

/// Returns true when a tool stays pinned outside group folding (`alwaysShowTools` or JS extension override).
pub(crate) fn is_pinned_tool(cfg: &TidyConfig, entry: &TranscriptEntry) -> bool {
    let TranscriptEntryKind::Tool {
        name,
        has_extension_override,
        ..
    } = &entry.kind
    else {
        return false;
    };
    if *has_extension_override {
        return true;
    }
    cfg.always_show_tools.iter().any(|keep| keep == name)
}

/// Returns true when a custom message is a background-job notification that should be hidden
/// when `tidy.hide_job_notifications` is active.
pub(crate) fn is_hidden_job_notification(cfg: &TidyConfig, entry: &TranscriptEntry) -> bool {
    if !cfg.background_jobs || !cfg.hide_job_notifications {
        return false;
    }
    match &entry.kind {
        TranscriptEntryKind::Custom {
            entry: raw,
            fallback,
            is_message: true,
        } => {
            let custom_type = raw
                .get("customType")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            custom_type == "process-notification"
                || custom_type == "background-job"
                || fallback.trim_start().starts_with("[process] ")
        }
        _ => false,
    }
}

/// Entry inside a contiguous tool/thinking group in exact transcript order.
#[derive(Debug, Clone)]
pub(crate) enum GroupEntry {
    Carrier { index: usize, runs: Vec<String> },
    Tool { index: usize },
}

/// One contiguous 3-level group between boundaries.
#[derive(Debug, Clone)]
pub(crate) struct ToolGroup {
    pub(crate) key: String,
    pub(crate) entries: Vec<GroupEntry>,
    pub(crate) tool_indices: Vec<usize>,
    pub(crate) member_indices: Vec<usize>,
}

/// Aggregated metrics for a group's Level-0 / Level-1 header line.
#[derive(Debug, Clone, Default)]
pub(crate) struct GroupSummary {
    pub(crate) count: usize,
    pub(crate) breakdown: Vec<(String, usize)>,
    pub(crate) nested: HashMap<String, Vec<(String, usize)>>,
    pub(crate) thoughts: usize,
    pub(crate) thinking: bool,
    pub(crate) duration_ms: f64,
    pub(crate) running: Option<String>,
    pub(crate) failed: usize,
    pub(crate) nested_failed: usize,
    pub(crate) jobs_running: usize,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct GroupAlign {
    pub(crate) name: usize,
    pub(crate) note: usize,
    pub(crate) duration: usize,
}

fn sorted_counts(counts: HashMap<String, usize>) -> Vec<(String, usize)> {
    let mut entries: Vec<(String, usize)> = counts.into_iter().collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    entries
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("{n} {one}")
    } else {
        format!("{n} {many}")
    }
}

/// Formats tool/group durations matching TS `tool-lines.ts::formatDuration` (`0.1s`, `1.2s`, `1m05s`).
pub(crate) fn format_group_duration(ms: f64) -> String {
    if !ms.is_finite() || ms < 0.0 {
        return String::new();
    }
    if ms < 60_000.0 {
        let tenths = (ms / 100.0).round() / 10.0;
        format!("{tenths:.1}s")
    } else {
        let total_secs = (ms / 1_000.0).round() as u64;
        format!("{}m{:02}s", total_secs / 60, total_secs % 60)
    }
}

fn format_elapsed_whole(ms: u64) -> String {
    let secs = (ms + 500) / 1_000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3_600, (secs % 3_600) / 60)
    }
}

fn extract_result_text(output: Option<&str>, render_result: Option<&serde_json::Value>) -> String {
    if let Some(content) = render_result
        .and_then(|v| v.get("content"))
        .and_then(serde_json::Value::as_array)
    {
        let mut parts = Vec::new();
        for block in content {
            if block.get("type").and_then(serde_json::Value::as_str) == Some("text")
                && let Some(text) = block.get("text").and_then(serde_json::Value::as_str)
            {
                parts.push(text);
            }
        }
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    output.unwrap_or("").to_string()
}

fn has_image_content(render_result: Option<&serde_json::Value>) -> bool {
    render_result
        .and_then(|v| v.get("content"))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("image"))
        })
}

fn real_lines(text: &str) -> Vec<&str> {
    text.split('\n')
        .filter(|line| {
            let t = line.trim();
            !t.is_empty()
                && t != "(no output)"
                && !line.starts_with("[Showing ")
                && !line.starts_with("Command exited with code")
                && !line.starts_with("Command terminated")
        })
        .collect()
}

fn output_line_count(text: &str, render_result: Option<&serde_json::Value>) -> usize {
    if let Some(trunc) = render_result
        .and_then(|v| v.get("details"))
        .and_then(|d| d.get("truncation"))
        && trunc.get("truncated").and_then(serde_json::Value::as_bool) == Some(true)
        && let Some(total) = trunc.get("totalLines").and_then(serde_json::Value::as_u64)
    {
        return total as usize;
    }
    real_lines(text).len()
}

/// Returns true when a tool failed with no real stdout/stderr text (TS `isSilentFailure`).
pub(crate) fn is_silent_failure(
    state: &TranscriptToolState,
    output: Option<&str>,
    render_result: Option<&serde_json::Value>,
) -> bool {
    let is_error = matches!(state, TranscriptToolState::Failed(_))
        || render_result
            .and_then(|r| r.get("isError"))
            .and_then(serde_json::Value::as_bool)
            == Some(true);
    if !is_error {
        return false;
    }
    let text = extract_result_text(output, render_result);
    real_lines(&text).is_empty()
}

/// Compact result summary for built-in tools (TS `summarizeResult`).
pub(crate) fn summarize_result(
    tool_name: &str,
    state: &TranscriptToolState,
    output: Option<&str>,
    render_result: Option<&serde_json::Value>,
) -> String {
    if matches!(
        state,
        TranscriptToolState::Pending | TranscriptToolState::Running
    ) {
        return String::new();
    }
    let is_error = matches!(state, TranscriptToolState::Failed(_))
        || render_result
            .and_then(|r| r.get("isError"))
            .and_then(serde_json::Value::as_bool)
            == Some(true);
    if tool_name == "read" && !is_error && has_image_content(render_result) {
        return "image".to_string();
    }
    let text = extract_result_text(output, render_result);
    match tool_name {
        "bash" => {
            if is_error {
                let source = if let TranscriptToolState::Failed(msg) = state {
                    format!("{text}\n{msg}")
                } else {
                    text
                };
                if let Some(code) = extract_exit_code(&source) {
                    return format!("exit {code}");
                }
                return String::new();
            }
            let lines = output_line_count(&text, render_result);
            if lines > 0 {
                plural(lines, "line", "lines")
            } else {
                "no output".to_string()
            }
        }
        "read" => {
            if is_error {
                String::new()
            } else {
                plural(output_line_count(&text, render_result), "line", "lines")
            }
        }
        "grep" => {
            if is_error {
                String::new()
            } else if text.trim() == "No matches found" {
                "no matches".to_string()
            } else {
                plural(output_line_count(&text, render_result), "match", "matches")
            }
        }
        "find" => {
            if is_error {
                String::new()
            } else if text.trim().starts_with("No files found") {
                "no files".to_string()
            } else {
                plural(output_line_count(&text, render_result), "file", "files")
            }
        }
        "ls" => {
            if is_error {
                String::new()
            } else if text.trim() == "(empty directory)" {
                "empty".to_string()
            } else {
                plural(output_line_count(&text, render_result), "entry", "entries")
            }
        }
        _ => String::new(),
    }
}

fn extract_exit_code(text: &str) -> Option<&str> {
    for needle in ["Command exited with code ", "exit status ", "exit code "] {
        if let Some(pos) = text.find(needle) {
            let rest = &text[pos + needle.len()..];
            let digits_end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            if digits_end > 0 {
                return Some(&rest[..digits_end]);
            }
        }
    }
    None
}

/// Shortens leading `cd <long/path> && cmd` -> `cd …/<last> && cmd` (TS `shortenCd`).
pub(crate) fn shorten_cd(line: &str) -> String {
    let Some(rest) = line.strip_prefix("cd") else {
        return line.to_string();
    };
    let trimmed = rest.trim_start_matches([' ', '\t']);
    if trimmed.len() == rest.len() {
        return line.to_string();
    }
    let (path, after_path) = if let Some(inner) = trimmed.strip_prefix('"') {
        let Some(end) = inner.find('"') else {
            return line.to_string();
        };
        let p = &inner[..end];
        if p.contains('$') || p.contains('`') {
            return line.to_string();
        }
        (p, &inner[end + 1..])
    } else if let Some(inner) = trimmed.strip_prefix('\'') {
        let Some(end) = inner.find('\'') else {
            return line.to_string();
        };
        (&inner[..end], &inner[end + 1..])
    } else {
        let end = trimmed
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(c, ';' | '&' | '|' | '\'' | '"' | '`' | '$' | '(' | ')')
            })
            .unwrap_or(trimmed.len());
        if end == 0 {
            return line.to_string();
        }
        (&trimmed[..end], &trimmed[end..])
    };

    let after_ws = after_path.trim_start_matches([' ', '\t']);
    let sep_len = if after_ws.starts_with("&&") {
        2
    } else if after_ws.starts_with(';') {
        1
    } else {
        return line.to_string();
    };
    let ws_before_sep = after_path.len() - after_ws.len();
    let after_sep = &after_ws[sep_len..];
    let tail = after_sep.trim_start_matches([' ', '\t']);
    if tail.is_empty() {
        return line.to_string();
    }
    let sep = &after_path[..ws_before_sep + sep_len + (after_sep.len() - tail.len())];
    let stripped = path.trim_end_matches('/');
    let Some(last) = stripped.rsplit('/').next() else {
        return line.to_string();
    };
    if last.is_empty() || last == "." || last == ".." {
        return line.to_string();
    }
    let short = format!("…/{last}");
    if short.chars().count() >= path.chars().count() {
        return line.to_string();
    }
    format!("cd {short}{sep}{tail}")
}

struct ArgParts {
    text: String,
    suffix: String,
    rest: Vec<String>,
}

fn one_line_parts(value: &str) -> ArgParts {
    let mut lines = value.split('\n');
    let first = lines.next().unwrap_or("").trim().to_string();
    let rest: Vec<String> = lines.map(ToString::to_string).collect();
    let suffix = if rest.is_empty() {
        String::new()
    } else {
        format!(" (+{} lines)", rest.len())
    };
    ArgParts {
        text: first,
        suffix,
        rest,
    }
}

fn arg_parts(args: Option<&serde_json::Value>, fallback_detail: Option<&str>) -> ArgParts {
    if let Some(obj) = args.and_then(serde_json::Value::as_object) {
        if let Some(cmd) = obj
            .get("command")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let mut parts = one_line_parts(cmd);
            parts.text = shorten_cd(&parts.text);
            return parts;
        }
        for key in ["path", "file_path", "filePath", "pattern", "url", "query"] {
            if let Some(val) = obj
                .get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return one_line_parts(val);
            }
        }
        for val in obj.values() {
            if let Some(s) = val.as_str().filter(|s| !s.is_empty()) {
                return one_line_parts(s);
            }
        }
    }
    if let Some(detail) = fallback_detail.filter(|s| !s.trim().is_empty()) {
        return one_line_parts(detail);
    }
    ArgParts {
        text: String::new(),
        suffix: String::new(),
        rest: Vec::new(),
    }
}

struct NestedSummary {
    kinds: String,
    breakdown: Vec<(String, usize)>,
    failed: usize,
}

fn summarize_nested_run(run: &NestedRun) -> NestedSummary {
    if run.calls.is_empty() {
        return NestedSummary {
            kinds: String::new(),
            breakdown: Vec::new(),
            failed: 0,
        };
    }
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut failed = 0usize;
    for call in &run.calls {
        let kind = tool_kind_name(&call.name).to_string();
        *counts.entry(kind).or_insert(0) += 1;
        if call.status.failed() {
            failed += 1;
        }
    }
    let breakdown = sorted_counts(counts);
    let kinds = breakdown
        .iter()
        .map(|(name, count)| format!("{name}×{count}"))
        .collect::<Vec<_>>()
        .join(" ");
    NestedSummary {
        kinds,
        breakdown,
        failed,
    }
}

/// Squeezes thinking text to one preview row, using a word-boundary sliding tail window when `tail == true`.
pub(crate) fn preview_text(text: &str, max_width: usize, tail: bool, ascii: bool) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if max_width <= 1 || flat.is_empty() {
        return String::new();
    }
    let ellipsis = if ascii { "..." } else { "…" };
    let ellipsis_w = UnicodeWidthStr::width(ellipsis);
    if !tail {
        return clip_plain(&flat, max_width, ellipsis);
    }
    if UnicodeWidthStr::width(flat.as_str()) <= max_width {
        return flat;
    }
    let budget = max_width.saturating_sub(ellipsis_w);
    if budget == 0 {
        return String::new();
    }
    let chars: Vec<(usize, char)> = flat.char_indices().collect();
    let mut used = 0usize;
    let mut start_idx = chars.len();
    for (pos, &(_, ch)) in chars.iter().enumerate().rev() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > budget {
            break;
        }
        used += cw;
        start_idx = pos;
    }
    let start_byte = chars.get(start_idx).map_or(flat.len(), |&(b, _)| b);
    let mut slice = &flat[start_byte..];
    if start_byte > 0
        && let Some(space) = slice.find(' ')
        && space + 1 < slice.len()
    {
        slice = &slice[space + 1..];
    }
    format!("{ellipsis}{}", clip_plain(slice, budget, ""))
}

fn clip_plain(text: &str, max_width: usize, ellipsis: &str) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    let ew = UnicodeWidthStr::width(ellipsis);
    if max_width <= ew {
        return ellipsis.chars().take(max_width).collect();
    }
    let budget = max_width - ew;
    let mut used = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > budget {
            break;
        }
        used += cw;
        out.push(ch);
    }
    out.push_str(ellipsis);
    out
}

fn split_at_cells(text: &str, cells: usize) -> Option<(String, String, usize)> {
    let clipped = clip_plain(text, cells, "");
    if clipped.is_empty() || !text.starts_with(&clipped) {
        return None;
    }
    if let Some(space) = clipped.rfind(' ')
        && space > clipped.len() / 2
    {
        return Some((
            clipped[..space].to_string(),
            text[space + 1..].to_string(),
            1,
        ));
    }
    Some((clipped.clone(), text[clipped.len()..].to_string(), 0))
}

struct OverflowRow {
    first: String,
    second: String,
    gap: usize,
    more: String,
    joined: bool,
}

fn second_row(
    text: &str,
    rest: &[String],
    budget: usize,
    room: usize,
    ascii: bool,
) -> Option<OverflowRow> {
    let ellipsis = if ascii { "..." } else { "…" };
    let clip = |val: &str, more: &str| {
        let cap = room.saturating_sub(UnicodeWidthStr::width(more));
        clip_plain(val, cap, ellipsis)
    };
    if UnicodeWidthStr::width(text) > budget {
        let (first, second, gap) = split_at_cells(text, budget)?;
        let more = if rest.is_empty() {
            String::new()
        } else {
            format!(" (+{} lines)", rest.len())
        };
        return Some(OverflowRow {
            first,
            second: clip(&second, &more),
            gap,
            more,
            joined: true,
        });
    }
    let next = rest.iter().position(|line| !line.trim().is_empty())?;
    let remaining = rest.len().saturating_sub(next + 1);
    let more = if remaining == 0 {
        String::new()
    } else {
        format!(" (+{remaining} lines)")
    };
    Some(OverflowRow {
        first: text.to_string(),
        second: clip(rest[next].trim(), &more),
        gap: 0,
        more,
        joined: false,
    })
}

pub(crate) fn tool_color_style(cfg: &TidyConfig, tool_name: &str, theme: &dyn TuiTheme) -> Style {
    let kind = tool_kind_name(tool_name);
    let key = cfg
        .tool_colors
        .get(tool_name)
        .or_else(|| cfg.tool_colors.get(kind))
        .or_else(|| {
            tool_name
                .starts_with("mcp__")
                .then(|| cfg.tool_colors.get("mcp"))
                .flatten()
        })
        .map(String::as_str)
        .unwrap_or("accent");
    theme.resolve_color_or(key, ThemeToken::Accent)
}

fn thinking_color_style(cfg: &TidyConfig, theme: &dyn TuiTheme) -> Style {
    theme.resolve_color_or(&cfg.thinking_color, ThemeToken::Warning)
}

fn spinner_glyph(animation_frame: usize, ascii: bool) -> &'static str {
    let frames = if ascii {
        &ASCII_SPINNER_FRAMES
    } else {
        &SPINNER_FRAMES
    };
    frames[animation_frame % frames.len()]
}

fn tool_duration_ms(
    state: &TranscriptToolState,
    started_elapsed_ms: Option<u64>,
    render_result: Option<&serde_json::Value>,
) -> Option<f64> {
    if matches!(
        state,
        TranscriptToolState::Pending | TranscriptToolState::Running
    ) {
        return None;
    }
    render_result
        .and_then(|r| r.get("durationMs"))
        .and_then(serde_json::Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .or_else(|| started_elapsed_ms.map(|ms| ms as f64))
}

fn tool_running_age_ms(
    state: &TranscriptToolState,
    started_elapsed_ms: Option<u64>,
) -> Option<u64> {
    if !matches!(
        state,
        TranscriptToolState::Pending | TranscriptToolState::Running
    ) {
        return None;
    }
    Some(started_elapsed_ms.unwrap_or(RUNNING_ROW_DELAY_MS))
}

pub(crate) fn thought_is_live(
    ui_state: &TidyUiState,
    entries: &[TranscriptEntry],
    index: usize,
    env: &TuiLayoutEnv<'_>,
    now: Instant,
) -> bool {
    if !env.is_running {
        return false;
    }
    let Some(TranscriptEntry {
        kind: TranscriptEntryKind::Assistant {
            streaming: true, ..
        },
        ..
    }) = entries.get(index)
    else {
        return false;
    };
    ui_state.runtime.read().ok().is_some_and(|rt| {
        rt.thought_growth.get(&index).is_some_and(|&(_, at)| {
            now.saturating_duration_since(at).as_millis() < u128::from(THOUGHT_LIVE_MS)
        })
    })
}

fn activity_for_tool<'a>(
    cfg: &TidyConfig,
    env: &'a TuiLayoutEnv<'_>,
    id: &ToolCallId,
) -> Option<&'a ActivitySnapshot> {
    if !cfg.background_jobs {
        return None;
    }
    ActivityLookup::by_tool_call(env.activities, id)
}

fn describe_activity(activity: &ActivitySnapshot, now_ms: u64) -> String {
    let took = activity.started_at_ms.map(|start| {
        let end = if activity.status.is_in_flight() {
            now_ms
        } else {
            activity.updated_at_ms.unwrap_or(now_ms)
        };
        format_elapsed_whole(end.saturating_sub(start))
    });
    let mut parts = Vec::new();
    match activity.status {
        ActivityStatus::Queued => parts.push("queued".to_string()),
        ActivityStatus::Starting | ActivityStatus::Running | ActivityStatus::Interrupting => {
            if let Some(ref t) = took {
                parts.push(format!("running {t}"));
            } else {
                parts.push("running".to_string());
            }
        }
        ActivityStatus::Completed => parts.push("exited 0".to_string()),
        ActivityStatus::Failed => parts.push("failed".to_string()),
        ActivityStatus::Interrupted => parts.push("killed".to_string()),
        ActivityStatus::TimedOut => parts.push("timed out".to_string()),
    }
    if !activity.status.is_in_flight()
        && let Some(t) = took
    {
        parts.push(t);
    }
    parts.join(" · ")
}

/// Computes the aggregate [`GroupSummary`] and optional next repaint delay (ms) for one tool/thinking group.
pub(crate) fn build_group_summary(
    ui_state: &TidyUiState,
    cfg: &TidyConfig,
    entries: &[TranscriptEntry],
    group: &ToolGroup,
    env: &TuiLayoutEnv<'_>,
    now: Instant,
) -> (GroupSummary, Option<u64>) {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut nested_map: HashMap<String, HashMap<String, usize>> = HashMap::new();
    let mut duration_ms = 0.0_f64;
    let mut running: Option<String> = None;
    let mut failed = 0usize;
    let mut nested_failed = 0usize;
    let mut jobs_running = 0usize;
    let mut thoughts = 0usize;
    let mut thinking = false;
    let mut next_repaint: Option<u64> = None;
    let mut note_repaint = |ms: u64| {
        let clamped = ms.max(16);
        next_repaint = Some(next_repaint.map_or(clamped, |cur| cur.min(clamped)));
    };
    let now_epoch_ms = env.now_ms.max(0) as u64;

    for entry in &group.entries {
        match entry {
            GroupEntry::Carrier { index, runs } => {
                thoughts += runs.len();
                if !runs.is_empty() && thought_is_live(ui_state, entries, *index, env, now) {
                    thinking = true;
                    note_repaint(THOUGHT_TICK_MS);
                }
            }
            GroupEntry::Tool { index } => {
                let Some(TranscriptEntry {
                    kind:
                        TranscriptEntryKind::Tool {
                            id,
                            name,
                            render_result,
                            state,
                            started_elapsed_ms,
                            ..
                        },
                    ..
                }) = entries.get(*index)
                else {
                    continue;
                };
                let is_partial = matches!(
                    state,
                    TranscriptToolState::Pending | TranscriptToolState::Running
                );
                let is_err = !is_partial
                    && (matches!(state, TranscriptToolState::Failed(_))
                        || render_result
                            .as_ref()
                            .and_then(|r| r.get("isError"))
                            .and_then(serde_json::Value::as_bool)
                            == Some(true));
                let act = activity_for_tool(cfg, env, id);
                let act_failed = act.is_some_and(|a| {
                    matches!(a.status, ActivityStatus::Failed | ActivityStatus::TimedOut)
                });
                if is_err || act_failed {
                    failed += 1;
                }
                if let Some(a) = act
                    && a.status.is_in_flight()
                {
                    let elapsed = a
                        .started_at_ms
                        .map_or(RUNNING_ROW_DELAY_MS, |s| now_epoch_ms.saturating_sub(s));
                    if elapsed < RUNNING_ROW_DELAY_MS {
                        note_repaint(RUNNING_ROW_DELAY_MS - elapsed);
                    } else {
                        jobs_running += 1;
                    }
                }
                let kind = tool_kind_name(name).to_string();
                *counts.entry(kind.clone()).or_insert(0) += 1;

                if !is_partial && let Some(run) = nested_run_of(render_result.as_ref()) {
                    let ns = summarize_nested_run(&run);
                    nested_failed += ns.failed;
                    if !ns.breakdown.is_empty() {
                        let owner = nested_map.entry(kind).or_default();
                        for (n_name, n_count) in ns.breakdown {
                            *owner.entry(n_name).or_insert(0) += n_count;
                        }
                    }
                }

                if let Some(ms) =
                    tool_duration_ms(state, *started_elapsed_ms, render_result.as_ref())
                {
                    duration_ms += ms;
                }
                if let Some(age) = tool_running_age_ms(state, *started_elapsed_ms) {
                    if age >= RUNNING_ROW_DELAY_MS {
                        if running.is_none() {
                            running = Some(name.clone());
                        }
                    } else {
                        note_repaint(RUNNING_ROW_DELAY_MS - age);
                    }
                }
            }
        }
    }

    let breakdown = sorted_counts(counts);
    let nested = nested_map
        .into_iter()
        .map(|(owner, map)| (owner, sorted_counts(map)))
        .collect();

    (
        GroupSummary {
            count: group.tool_indices.len(),
            breakdown,
            nested,
            thoughts,
            thinking,
            duration_ms,
            running,
            failed,
            nested_failed,
            jobs_running,
        },
        next_repaint,
    )
}

fn compute_group_align(entries: &[TranscriptEntry], group: &ToolGroup) -> GroupAlign {
    let mut name = NAME_COLUMN_MIN;
    let mut note = 0usize;
    let mut duration = 0usize;
    for &idx in &group.tool_indices {
        let Some(TranscriptEntry {
            kind:
                TranscriptEntryKind::Tool {
                    name: tool_name,
                    output,
                    render_result,
                    state,
                    started_elapsed_ms,
                    ..
                },
            ..
        }) = entries.get(idx)
        else {
            continue;
        };
        name = name.max(UnicodeWidthStr::width(tool_name.as_str()));
        let mut n = summarize_result(tool_name, state, output.as_deref(), render_result.as_ref());
        if n.is_empty()
            && !matches!(
                state,
                TranscriptToolState::Pending | TranscriptToolState::Running
            )
            && let Some(run) = nested_run_of(render_result.as_ref())
        {
            let ns = summarize_nested_run(&run);
            if ns.failed > 0 {
                n = format!("{} failed", ns.failed);
            }
        }
        note = note.max(UnicodeWidthStr::width(n.as_str()));
        if let Some(ms) = tool_duration_ms(state, *started_elapsed_ms, render_result.as_ref())
            && ms > 0.0
        {
            duration = duration.max(UnicodeWidthStr::width(format_group_duration(ms).as_str()));
        }
    }
    name = name.min(NAME_COLUMN_MAX);
    GroupAlign {
        name,
        note,
        duration,
    }
}

fn command_column(tool_name: &str, icons: bool, align: GroupAlign) -> usize {
    let icon_w = if icons {
        UnicodeWidthStr::width(tool_kind_icon(tool_name)) + 1
    } else {
        0
    };
    let name_w = UnicodeWidthStr::width(tool_name);
    let pad = align.name.saturating_sub(name_w);
    1 + icon_w + name_w + 1 + 1 + (pad + 1) + 1
}

fn thought_gap(label_width: usize, icons: bool, align: Option<GroupAlign>) -> usize {
    let Some(a) = align else {
        return 2;
    };
    let target = (if icons { 2 } else { 0 }) + a.name + 4;
    target.saturating_sub(label_width).max(2)
}

fn thought_column(icons: bool, align: Option<GroupAlign>, spinner: Option<&str>) -> usize {
    let glyph = spinner.or_else(|| icons.then_some(THOUGHT_ICON));
    let label_text = match glyph {
        Some(g) => format!("{g} thinking"),
        None => "thinking".to_string(),
    };
    let lw = UnicodeWidthStr::width(label_text.as_str());
    1 + lw + thought_gap(lw, icons, align)
}

#[allow(clippy::too_many_arguments)]
fn format_group_header_line(
    cfg: &TidyConfig,
    group_key: &str,
    summary: &GroupSummary,
    open: bool,
    pad: usize,
    width: usize,
    env: &TuiLayoutEnv<'_>,
    theme: &dyn TuiTheme,
    icons: bool,
    ascii: bool,
) -> (Line<'static>, TuiSpot) {
    let hovered = is_spot_hovered(env.hovered_spot.as_ref(), ACTION_GROUP_HEADER, group_key);
    let glyph = if open {
        if ascii { "v" } else { "▾" }
    } else if hovered {
        if ascii { ">" } else { "▶" }
    } else if ascii {
        ">"
    } else {
        "▸"
    };
    let sep_text = if ascii { " | " } else { " · " };
    let muted = theme.fg(ThemeToken::Muted);
    let calls = plural(summary.count, "call", "calls");

    let mut parts: Vec<Vec<Span<'static>>> = Vec::new();
    if open {
        parts.push(vec![
            Span::styled(format!("{glyph} "), theme.fg(ThemeToken::Accent)),
            Span::styled(calls, theme.fg(ThemeToken::ToolTitle)),
        ]);
    } else {
        parts.push(vec![Span::styled(format!("{glyph} {calls}"), muted)]);
    }

    if !summary.breakdown.is_empty() {
        let mut bd_spans = Vec::new();
        for (idx, (name, count)) in summary.breakdown.iter().enumerate() {
            if idx > 0 {
                bd_spans.push(Span::styled("  ", muted));
            }
            if icons {
                bd_spans.push(Span::styled(
                    format!("{} ", tool_kind_icon(name)),
                    tool_color_style(cfg, name, theme),
                ));
            }
            let nested_suffix = if !open
                && let Some(own) = summary.nested.get(name)
                && !own.is_empty()
            {
                let inner = own
                    .iter()
                    .map(|(k, c)| format!("{k}×{c}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                format!(" ({inner})")
            } else {
                String::new()
            };
            bd_spans.push(Span::styled(
                format!("{name}×{count}{nested_suffix}"),
                muted,
            ));
        }
        parts.push(bd_spans);
    }

    if summary.failed > 0 {
        let style = if open {
            muted
        } else {
            theme.fg(ThemeToken::Error)
        };
        parts.push(vec![Span::styled(
            format!("{} failed", summary.failed),
            style,
        )]);
    }
    if summary.nested_failed > 0 {
        let style = if open {
            muted
        } else {
            theme.fg(ThemeToken::Error)
        };
        parts.push(vec![Span::styled(
            format!("{} nested failed", summary.nested_failed),
            style,
        )]);
    }

    if summary.thinking || summary.thoughts > 0 {
        let spin = spinner_glyph(env.animation_frame, ascii);
        let t_glyph = if summary.thinking {
            Some(spin)
        } else if icons {
            Some(THOUGHT_ICON)
        } else {
            None
        };
        let label = match t_glyph {
            Some(g) => format!(
                "{g} {}",
                if summary.thinking {
                    "thinking".to_string()
                } else {
                    plural(summary.thoughts, "thought", "thoughts")
                }
            ),
            None => {
                if summary.thinking {
                    "thinking".to_string()
                } else {
                    plural(summary.thoughts, "thought", "thoughts")
                }
            }
        };
        let insert_at = parts.len().saturating_sub(usize::from(summary.failed > 0));
        parts.insert(
            insert_at,
            vec![Span::styled(label, thinking_color_style(cfg, theme))],
        );
    }

    if summary.jobs_running > 0 {
        let spin = spinner_glyph(env.animation_frame, ascii);
        parts.push(vec![Span::styled(
            format!("{spin} {} running", summary.jobs_running),
            theme.fg(ThemeToken::Accent),
        )]);
    }

    if let Some(ref running) = summary.running {
        parts.push(vec![Span::styled(
            format!("running {running}"),
            theme.fg(ThemeToken::Warning),
        )]);
    } else if cfg.show_duration && summary.duration_ms > 0.0 {
        let dur = format_group_duration(summary.duration_ms);
        if !dur.is_empty() {
            parts.push(vec![Span::styled(dur, muted)]);
        }
    }

    let mut row = Vec::new();
    if pad > 0 {
        row.push(Span::raw(" ".repeat(pad)));
    }
    row.push(Span::raw(" "));
    for (idx, part) in parts.into_iter().enumerate() {
        if idx > 0 {
            row.push(Span::styled(sep_text, muted));
        }
        row.extend(part);
    }
    let line = if hovered {
        hover_band_line(Line::from(row), width, theme)
    } else {
        Line::from(clip_spans_to_width(row, width, ascii))
    };
    let spot = make_spot(
        0,
        pad,
        width.max(pad + 1),
        ACTION_GROUP_HEADER,
        group_key.to_string(),
        TuiHoverBand::FullLine,
    );
    (line, spot)
}

fn highlight_bash_ratatui(cmd: &str, theme: &dyn TuiTheme) -> Vec<Span<'static>> {
    highlight_bash_spans(cmd)
        .into_iter()
        .map(|span| {
            let mut style = span
                .style
                .fg
                .as_ref()
                .and_then(|c| theme.resolve_style_color(c))
                .map(|fg| Style::default().fg(fg))
                .unwrap_or_else(|| theme.fg(ThemeToken::ToolOutput));
            if span.style.modifiers.bold {
                style = style.add_modifier(Modifier::BOLD);
            }
            Span::styled(span.text, style)
        })
        .collect()
}

fn slice_spans_by_col(
    spans: &[Span<'static>],
    col_start: usize,
    col_len: usize,
) -> Vec<Span<'static>> {
    if col_len == 0 {
        return Vec::new();
    }
    let col_end = col_start + col_len;
    let mut cur = 0usize;
    let mut out = Vec::new();
    for span in spans {
        let mut buf = String::new();
        for ch in span.content.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            let next = cur + cw;
            if next > col_start && cur < col_end {
                buf.push(ch);
            }
            cur = next;
            if cur >= col_end {
                break;
            }
        }
        if !buf.is_empty() {
            out.push(Span::styled(buf, span.style));
        }
        if cur >= col_end {
            break;
        }
    }
    out
}

fn paint_bash_joined(
    first: &str,
    second: &str,
    gap: usize,
    theme: &dyn TuiTheme,
) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
    let joined = format!("{first}{}{second}", " ".repeat(gap));
    let spans = highlight_bash_ratatui(&joined, theme);
    let first_w = UnicodeWidthStr::width(first);
    let second_w = UnicodeWidthStr::width(second);
    (
        slice_spans_by_col(&spans, 0, first_w),
        slice_spans_by_col(&spans, first_w + gap, second_w),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_tool_row_lines(
    cfg: &TidyConfig,
    entries: &[TranscriptEntry],
    index: usize,
    align: GroupAlign,
    is_expanded_l2: bool,
    hovered: bool,
    pad: usize,
    width: usize,
    env: &TuiLayoutEnv<'_>,
    theme: &dyn TuiTheme,
    icons: bool,
    ascii: bool,
) -> Vec<Line<'static>> {
    let Some(TranscriptEntry {
        kind:
            TranscriptEntryKind::Tool {
                id,
                name,
                detail,
                input,
                output,
                render_result,
                state,
                started_elapsed_ms,
                ..
            },
        ..
    }) = entries.get(index)
    else {
        return Vec::new();
    };

    let pad_str = " ".repeat(pad);
    let gutter_style = theme.fg(ThemeToken::BorderMuted);
    let gutter_normal = if ascii { " |" } else { " │" };
    let gutter_tick = if ascii { " |-" } else { " ├─" };
    let row_width = width.saturating_sub(pad + GUTTER_CELLS).max(4);
    let prefix_line = |row_spans: Vec<Span<'static>>, is_first: bool| -> Line<'static> {
        let mut full = Vec::with_capacity(row_spans.len() + 3);
        if !pad_str.is_empty() {
            full.push(Span::raw(pad_str.clone()));
        }
        if is_first && is_expanded_l2 {
            full.push(Span::styled(gutter_tick, gutter_style));
            let mut iter = row_spans.into_iter();
            if let Some(first) = iter.next() {
                if let Some(rest) = first.content.strip_prefix(' ') {
                    if !rest.is_empty() {
                        full.push(Span::styled(rest.to_string(), first.style));
                    }
                } else {
                    full.push(first);
                }
            }
            full.extend(iter);
        } else {
            full.push(Span::styled(gutter_normal, gutter_style));
            full.extend(row_spans);
        }
        if hovered {
            hover_band_line(Line::from(full), width, theme)
        } else {
            Line::from(clip_spans_to_width(full, width, ascii))
        }
    };

    if let Some(activity) = activity_for_tool(cfg, env, id) {
        let spin = spinner_glyph(env.animation_frame, ascii);
        let (status_glyph, status_style) = match activity.status {
            ActivityStatus::Queued
            | ActivityStatus::Starting
            | ActivityStatus::Running
            | ActivityStatus::Interrupting => (spin, theme.fg(ThemeToken::Accent)),
            ActivityStatus::Completed => {
                (if ascii { "+" } else { "✓" }, theme.fg(ThemeToken::Success))
            }
            ActivityStatus::Failed | ActivityStatus::TimedOut => {
                (if ascii { "x" } else { "✗" }, theme.fg(ThemeToken::Error))
            }
            ActivityStatus::Interrupted => {
                (if ascii { "-" } else { "⊘" }, theme.fg(ThemeToken::Muted))
            }
        };
        let icon = if icons {
            format!("{} ", tool_kind_icon(name))
        } else {
            String::new()
        };
        let name_pad = align
            .name
            .saturating_sub(UnicodeWidthStr::width(name.as_str()));
        let job_name = activity
            .status_bar_label
            .as_deref()
            .unwrap_or(activity.kind.as_str())
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let desc = describe_activity(activity, env.now_ms.max(0) as u64);
        let desc_style = match activity.status {
            ActivityStatus::Failed | ActivityStatus::TimedOut => theme.fg(ThemeToken::Error),
            ActivityStatus::Running | ActivityStatus::Starting | ActivityStatus::Queued => {
                theme.fg(ThemeToken::Warning)
            }
            _ => theme.fg(ThemeToken::Muted),
        };
        let row_spans = vec![
            Span::raw(" "),
            Span::styled(format!("{icon}{name}"), tool_color_style(cfg, name, theme)),
            Span::raw(" "),
            Span::styled(status_glyph, status_style),
            Span::raw(" ".repeat(name_pad + 1)),
            Span::styled(format!(" {job_name}"), theme.fg(ThemeToken::ToolOutput)),
            Span::raw("  "),
            Span::styled(desc, desc_style),
        ];
        return vec![prefix_line(row_spans, true)];
    }

    let is_partial = matches!(
        state,
        TranscriptToolState::Pending | TranscriptToolState::Running
    );
    let is_error = !is_partial
        && (matches!(state, TranscriptToolState::Failed(_))
            || render_result
                .as_ref()
                .and_then(|r| r.get("isError"))
                .and_then(serde_json::Value::as_bool)
                == Some(true));
    let silent = is_silent_failure(state, output.as_deref(), render_result.as_ref());
    let dim_style = theme.fg(ThemeToken::Dim);
    let muted_style = theme.fg(ThemeToken::Muted);
    let body_text_style = if silent {
        dim_style
    } else {
        theme.fg(ThemeToken::ToolOutput)
    };
    let meta_style = if silent { dim_style } else { muted_style };

    let (status_glyph, status_style) = if is_partial {
        (if ascii { "." } else { "⋯" }, muted_style)
    } else if is_error {
        (if ascii { "x" } else { "✗" }, theme.fg(ThemeToken::Error))
    } else {
        (if ascii { "+" } else { "✓" }, theme.fg(ThemeToken::Success))
    };

    let icon = if icons {
        format!("{} ", tool_kind_icon(name))
    } else {
        String::new()
    };
    let name_style = if silent {
        dim_style
    } else {
        tool_color_style(cfg, name, theme)
    };
    let name_pad = align
        .name
        .saturating_sub(UnicodeWidthStr::width(name.as_str()));
    let head_spans = vec![
        Span::raw(" "),
        Span::styled(format!("{icon}{name}"), name_style),
        Span::raw(" "),
        Span::styled(status_glyph, status_style),
        Span::raw(" ".repeat(name_pad + 1)),
    ];
    let head_w = spans_width(&head_spans);

    let parsed_args = input
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
    let nested = (!is_partial)
        .then(|| nested_run_of(render_result.as_ref()))
        .flatten()
        .map(|run| summarize_nested_run(&run));
    let parts = if let Some(ref ns) = nested
        && !ns.kinds.is_empty()
    {
        ArgParts {
            text: ns.kinds.clone(),
            suffix: String::new(),
            rest: Vec::new(),
        }
    } else {
        arg_parts(parsed_args.as_ref(), detail.as_deref())
    };

    let note = summarize_result(name, state, output.as_deref(), render_result.as_ref());
    let failed_note = nested
        .as_ref()
        .filter(|ns| ns.failed > 0)
        .map(|ns| format!("{} failed", ns.failed))
        .unwrap_or_default();
    let duration = if cfg.show_duration
        && let Some(ms) = tool_duration_ms(state, *started_elapsed_ms, render_result.as_ref())
        && ms > 0.0
    {
        format_group_duration(ms)
    } else {
        String::new()
    };

    let shown_note = if !note.is_empty() {
        note.as_str()
    } else {
        failed_note.as_str()
    };
    let note_pad = align
        .note
        .saturating_sub(UnicodeWidthStr::width(shown_note));
    let dur_pad = align
        .duration
        .saturating_sub(UnicodeWidthStr::width(duration.as_str()));

    let mut tail_spans: Vec<Span<'static>> = Vec::new();
    if !note.is_empty() || !failed_note.is_empty() {
        if note_pad > 0 {
            tail_spans.push(Span::raw(" ".repeat(note_pad)));
        }
        if !note.is_empty() {
            tail_spans.push(Span::styled(note.clone(), meta_style));
        }
        if !note.is_empty() && !failed_note.is_empty() {
            tail_spans.push(Span::styled(if ascii { " | " } else { " · " }, muted_style));
        }
        if !failed_note.is_empty() {
            tail_spans.push(Span::styled(failed_note, theme.fg(ThemeToken::Error)));
        }
    }
    if !duration.is_empty() {
        if !tail_spans.is_empty() {
            tail_spans.push(Span::styled(if ascii { " | " } else { " · " }, muted_style));
        }
        if dur_pad > 0 {
            tail_spans.push(Span::raw(" ".repeat(dur_pad)));
        }
        tail_spans.push(Span::styled(duration, meta_style));
    }

    let has_tail = !tail_spans.is_empty();
    let tail_with_lead_w = if has_tail {
        2 + spans_width(&tail_spans)
    } else {
        0
    };
    let hint_spans: Vec<Span<'static>> = if hovered {
        vec![Span::styled(if ascii { "  >" } else { "  ›" }, muted_style)]
    } else {
        Vec::new()
    };
    let hint_w = spans_width(&hint_spans);

    let fixed = head_w + 1 + hint_w;
    let keep_tail = has_tail && row_width >= fixed + tail_with_lead_w + MIN_ARG_CELLS;
    let mut budget = row_width.saturating_sub(fixed + if keep_tail { tail_with_lead_w } else { 0 });
    let mut shown_suffix = parts.suffix.clone();
    let suffix_w = UnicodeWidthStr::width(shown_suffix.as_str());
    if budget.saturating_sub(suffix_w) < MIN_ARG_CELLS {
        shown_suffix.clear();
    } else {
        budget = budget.saturating_sub(suffix_w);
    }

    let highlight = cfg.highlight_bash && !silent && name == "bash";
    let paint_arg = |val: &str, more: &str| -> Vec<Span<'static>> {
        if highlight {
            let mut out = highlight_bash_ratatui(val, theme);
            if !more.is_empty() {
                out.push(Span::styled(more.to_string(), muted_style));
            }
            out
        } else {
            vec![Span::styled(format!("{val}{more}"), body_text_style)]
        }
    };

    let room = row_width.saturating_sub(head_w + 1);
    let overflow =
        if cfg.tool_row_lines == 2 && !parts.text.is_empty() && budget > 1 && room >= MIN_ARG_CELLS
        {
            second_row(&parts.text, &parts.rest, budget, room, ascii)
        } else {
            None
        };

    let (detail_spans, below_spans) = if let Some(ov) = overflow {
        let (first_spans, second_spans) = if highlight && ov.joined {
            paint_bash_joined(&ov.first, &ov.second, ov.gap, theme)
        } else {
            (paint_arg(&ov.first, ""), paint_arg(&ov.second, ""))
        };
        let mut d = vec![Span::raw(" ")];
        d.extend(first_spans);
        let mut b = vec![Span::raw(" ".repeat(head_w + 1))];
        b.extend(second_spans);
        if !ov.more.is_empty() {
            b.push(Span::styled(ov.more, muted_style));
        }
        (d, Some(b))
    } else if !parts.text.is_empty() && budget > 1 {
        let ellipsis = if ascii { "..." } else { "…" };
        let clipped = clip_plain(&parts.text, budget, ellipsis);
        let mut d = vec![Span::raw(" ")];
        d.extend(paint_arg(&clipped, &shown_suffix));
        (d, None)
    } else {
        (Vec::new(), None)
    };

    let mut row1 = head_spans;
    row1.extend(detail_spans);
    if keep_tail {
        let used = spans_width(&row1) + hint_w + tail_with_lead_w;
        let gap = row_width.saturating_sub(used);
        row1.push(Span::raw(" ".repeat(gap + 2)));
        row1.extend(tail_spans);
    }
    row1.extend(hint_spans);

    let mut out = vec![prefix_line(row1, true)];
    if let Some(row2) = below_spans {
        out.push(prefix_line(row2, false));
    }
    out
}

fn format_thought_row_spans(
    cfg: &TidyConfig,
    preview: &str,
    align: Option<GroupAlign>,
    quiet: bool,
    spinner: Option<&str>,
    theme: &dyn TuiTheme,
    icons: bool,
) -> Vec<Span<'static>> {
    let glyph = spinner.or_else(|| icons.then_some(THOUGHT_ICON));
    let label_text = match glyph {
        Some(g) => format!("{g} thinking"),
        None => "thinking".to_string(),
    };
    let label_w = UnicodeWidthStr::width(label_text.as_str());
    let gap = thought_gap(label_w, icons, align);
    let label_style = thinking_color_style(cfg, theme).add_modifier(Modifier::ITALIC);
    let body_style = theme
        .fg(if quiet {
            ThemeToken::Dim
        } else {
            ThemeToken::ThinkingText
        })
        .add_modifier(Modifier::ITALIC);
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(label_text, label_style),
        Span::raw(" ".repeat(gap)),
    ];
    if !preview.is_empty() {
        spans.push(Span::styled(preview.to_string(), body_style));
    }
    spans
}

/// Renders one standalone thinking segment on a boundary assistant message.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_standalone_thinking_segment(
    ui_state: &TidyUiState,
    cfg: &TidyConfig,
    entries: &[TranscriptEntry],
    transcript_index: usize,
    segment_index: usize,
    thinking_text: &str,
    streaming: bool,
    width: usize,
    env: &TuiLayoutEnv<'_>,
    host: &dyn TuiHost,
) -> (
    Vec<Line<'static>>,
    Vec<TuiSpot>,
    Option<Arc<dyn Any + Send + Sync>>,
) {
    let theme = host.theme();
    let pad = env.pad;
    let ascii = env.icon_set == PresentationIconSet::Ascii || theme.ascii_only();
    let icons = cfg.icons && !ascii;
    let expanded = ui_state.thought_expanded(transcript_index, segment_index);
    let live =
        streaming && thought_is_live(ui_state, entries, transcript_index, env, Instant::now());
    let spinner = live.then(|| spinner_glyph(env.animation_frame, ascii));
    let payload = format!("\n{transcript_index}\n{segment_index}");
    let hovered = is_spot_hovered(
        env.hovered_spot.as_ref(),
        ACTION_GROUP_THOUGHT_ROW,
        &payload,
    );

    if expanded {
        let inner_w = width.saturating_sub(pad.saturating_mul(2) + 4).max(8);
        let thinking_style = theme
            .fg(ThemeToken::ThinkingText)
            .add_modifier(Modifier::ITALIC);
        let rendered = host.render_markdown(
            thinking_text,
            MarkdownOpts {
                width: Some(inner_w),
                padding_x: 0,
                padding_y: 0,
                code_block_indent: env.code_block_indent,
                default_style: Some(thinking_style),
                hyperlinks: env.hyperlinks,
                streaming,
                allow_mermaid: false,
                show_images: false,
                chip_prefix: None,
                run_middleware: false,
            },
        );
        let (body, leading_blank) = trim_blank_line_edges_with_offset(rendered.lines);
        let body_len = body.len();
        let border_style = thinking_color_style(cfg, theme);
        let glyph = spinner.or_else(|| icons.then_some(THOUGHT_ICON));
        let label = match glyph {
            Some(g) => format!("{g} thinking"),
            None => "thinking".to_string(),
        };
        let mut opts = TidyFrameOptions::new(
            TidyStyle::Frame,
            width.saturating_sub(pad.saturating_mul(2)).max(6),
            pad,
            border_style,
        );
        opts.title_spans = vec![Span::styled(
            label,
            border_style.add_modifier(Modifier::ITALIC),
        )];
        opts.icons = icons;
        opts.ascii = ascii;
        let (lines, mut spots) = render_tidy_frame_lines(body, &opts, theme);
        let attachments = host.transform_attachments(
            rendered.host_attachments,
            opts.attachment_transform(leading_blank, Some(body_len)),
        );
        spots.push(make_spot(
            0,
            pad,
            width.saturating_sub(pad).max(pad + 1),
            ACTION_GROUP_THOUGHT_ROW,
            payload,
            TuiHoverBand::FullLine,
        ));
        return (lines, spots, attachments);
    }

    let label_cells = if icons || spinner.is_some() { 12 } else { 10 };
    let avail = width.saturating_sub(pad.saturating_mul(2) + label_cells + 1);
    let budget = if live {
        avail
    } else {
        avail.min(THOUGHT_PREVIEW_CELLS)
    };
    let preview = preview_text(thinking_text, budget, live, ascii);
    let mut row = Vec::new();
    if pad > 0 {
        row.push(Span::raw(" ".repeat(pad)));
    }
    row.extend(format_thought_row_spans(
        cfg, &preview, None, false, spinner, theme, icons,
    ));
    let line = if hovered {
        hover_band_line(Line::from(row), width, theme)
    } else {
        Line::from(clip_spans_to_width(row, width, ascii))
    };
    let spot = make_spot(
        0,
        pad,
        width.saturating_sub(pad).max(pad + 1),
        ACTION_GROUP_THOUGHT_ROW,
        payload,
        TuiHoverBand::FullLine,
    );
    (vec![line], vec![spot], None)
}

/// Renders one complete 3-level [`ToolGroup`] into a [`RenderedBlock`] plus optional repaint delay.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_tool_group_block(
    ui_state: &TidyUiState,
    cfg: &TidyConfig,
    entries: &[TranscriptEntry],
    group: &ToolGroup,
    anchored_by_tool: &HashMap<String, Vec<AnchoredDelegateNotice>>,
    width: usize,
    env: &TuiLayoutEnv<'_>,
    host: &dyn TuiHost,
) -> (RenderedBlock, Option<u64>) {
    let now = Instant::now();
    let theme = host.theme();
    let pad = env.pad;
    let width_usize = width.max(1);
    let ascii = env.icon_set == PresentationIconSet::Ascii || theme.ascii_only();
    let icons = cfg.icons && !ascii;
    let open = ui_state.group_is_open(&group.key, cfg.group_open);
    let (summary, next_repaint) = build_group_summary(ui_state, cfg, entries, group, env, now);
    let align = compute_group_align(entries, group);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut spots: Vec<TuiSpot> = Vec::new();
    let mut attachment_parts: Vec<Arc<dyn Any + Send + Sync>> = Vec::new();

    let (header_line, header_spot) = format_group_header_line(
        cfg,
        &group.key,
        &summary,
        open,
        pad,
        width_usize,
        env,
        theme,
        icons,
        ascii,
    );
    lines.push(header_line);
    spots.push(header_spot);

    let pad_str = " ".repeat(pad);
    let gutter_style = theme.fg(ThemeToken::BorderMuted);
    let gutter_normal = if ascii { " |" } else { " │" };
    let gutter_tick = if ascii { " |-" } else { " ├─" };

    let metrics_w = 2 + if align.note > 0 { align.note + 3 } else { 0 } + align.duration;
    let thought_context =
        pad + GUTTER_CELLS + 1 + if icons { 2 } else { 0 } + align.name + 4 + metrics_w;
    let thought_budget = width_usize.saturating_sub(thought_context).max(8);

    for entry in &group.entries {
        match entry {
            GroupEntry::Carrier { index, runs } => {
                if runs.is_empty() {
                    continue;
                }
                let live = thought_is_live(ui_state, entries, *index, env, now);
                if !open && !live {
                    continue;
                }
                for (seg_idx, run_text) in runs.iter().enumerate() {
                    let payload = format!("{}\n{}\n{}", group.key, index, seg_idx);
                    let hovered = is_spot_hovered(
                        env.hovered_spot.as_ref(),
                        ACTION_GROUP_THOUGHT_ROW,
                        &payload,
                    );
                    let expanded = open && ui_state.thought_expanded(*index, seg_idx);
                    if expanded {
                        let col = thought_column(icons, Some(align), None);
                        let body_w = width_usize.saturating_sub(pad + GUTTER_CELLS + col).max(8);
                        let thinking_style = theme
                            .fg(ThemeToken::ThinkingText)
                            .add_modifier(Modifier::ITALIC);
                        let rendered = host.render_markdown(
                            run_text,
                            MarkdownOpts {
                                width: Some(body_w),
                                padding_x: 0,
                                padding_y: 0,
                                code_block_indent: env.code_block_indent,
                                default_style: Some(thinking_style),
                                hyperlinks: env.hyperlinks,
                                streaming: live,
                                allow_mermaid: false,
                                show_images: false,
                                chip_prefix: None,
                                run_middleware: false,
                            },
                        );
                        let (body_lines, leading_blank) =
                            trim_blank_line_edges_with_offset(rendered.lines);
                        let body_len = body_lines.len();
                        let label_spans = format_thought_row_spans(
                            cfg,
                            "",
                            Some(align),
                            false,
                            None,
                            theme,
                            icons,
                        );
                        let mut first_row = Vec::new();
                        if !pad_str.is_empty() {
                            first_row.push(Span::raw(pad_str.clone()));
                        }
                        first_row.push(Span::styled(gutter_tick, gutter_style));
                        let mut iter = label_spans.into_iter();
                        if let Some(first_sp) = iter.next()
                            && first_sp.content != " "
                        {
                            first_row.push(first_sp);
                        }
                        first_row.extend(iter);
                        let mut body_iter = body_lines.into_iter();
                        if let Some(first_body) = body_iter.next() {
                            first_row.extend(first_body.spans);
                        }
                        let row_idx = lines.len();
                        let col_shift = pad + GUTTER_CELLS + col;
                        if let Some(att) = host.transform_attachments(
                            rendered.host_attachments,
                            AttachmentTransform {
                                skip_rows: leading_blank,
                                max_rows: Some(body_len),
                                max_cols: Some(width_usize.saturating_sub(col_shift)),
                                row_offset: row_idx,
                                col_offset: col_shift,
                            },
                        ) {
                            attachment_parts.push(att);
                        }
                        lines.push(if hovered {
                            hover_band_line(Line::from(first_row), width_usize, theme)
                        } else {
                            Line::from(clip_spans_to_width(first_row, width_usize, ascii))
                        });
                        spots.push(make_spot(
                            row_idx,
                            pad,
                            width_usize.max(pad + 1),
                            ACTION_GROUP_THOUGHT_ROW,
                            payload,
                            TuiHoverBand::FullLine,
                        ));
                        let body_pad = " ".repeat(col);
                        for extra in body_iter {
                            let mut row = Vec::with_capacity(extra.spans.len() + 3);
                            if !pad_str.is_empty() {
                                row.push(Span::raw(pad_str.clone()));
                            }
                            row.push(Span::styled(gutter_normal, gutter_style));
                            row.push(Span::raw(body_pad.clone()));
                            row.extend(extra.spans);
                            lines.push(Line::from(clip_spans_to_width(row, width_usize, ascii)));
                        }
                    } else {
                        let preview = preview_text(run_text, thought_budget, live, ascii);
                        let row_spans = format_thought_row_spans(
                            cfg,
                            &preview,
                            Some(align),
                            !live,
                            None,
                            theme,
                            icons,
                        );
                        let mut full = Vec::with_capacity(row_spans.len() + 2);
                        if !pad_str.is_empty() {
                            full.push(Span::raw(pad_str.clone()));
                        }
                        full.push(Span::styled(gutter_normal, gutter_style));
                        full.extend(row_spans);
                        let row_idx = lines.len();
                        lines.push(if hovered {
                            hover_band_line(Line::from(full), width_usize, theme)
                        } else {
                            Line::from(clip_spans_to_width(full, width_usize, ascii))
                        });
                        spots.push(make_spot(
                            row_idx,
                            pad,
                            width_usize.max(pad + 1),
                            ACTION_GROUP_THOUGHT_ROW,
                            payload,
                            TuiHoverBand::FullLine,
                        ));
                    }
                }
            }
            GroupEntry::Tool { index } => {
                let Some(TranscriptEntry {
                    kind:
                        TranscriptEntryKind::Tool {
                            id,
                            name,
                            state,
                            started_elapsed_ms,
                            ..
                        },
                    ..
                }) = entries.get(*index)
                else {
                    continue;
                };
                if !open {
                    let running_long_enough = tool_running_age_ms(state, *started_elapsed_ms)
                        .is_some_and(|age| age >= RUNNING_ROW_DELAY_MS);
                    let job_long_enough = activity_for_tool(cfg, env, id).is_some_and(|a| {
                        a.status.is_in_flight()
                            && a.started_at_ms.is_none_or(|s| {
                                let now_ms = env.now_ms.max(0) as u64;
                                now_ms.saturating_sub(s) >= RUNNING_ROW_DELAY_MS
                            })
                    });
                    if !running_long_enough && !job_long_enough {
                        if let Some(notices) = anchored_by_tool.get(id.as_str()) {
                            let prefix = format!("{pad_str}{gutter_normal} ");
                            let base_line = lines.len();
                            let (n_lines, n_spots, n_attachments) = render_anchored_notice_rows(
                                ui_state,
                                cfg,
                                notices,
                                true,
                                &prefix,
                                pad,
                                width_usize,
                                env,
                                host,
                            );
                            if let Some(att) = host.transform_attachments(
                                n_attachments,
                                AttachmentTransform {
                                    row_offset: base_line,
                                    ..AttachmentTransform::default()
                                },
                            ) {
                                attachment_parts.push(att);
                            }
                            for mut s in n_spots {
                                s.line += base_line;
                                spots.push(s);
                            }
                            lines.extend(n_lines);
                        }
                        continue;
                    }
                }

                let payload = format!("{}\n{}", group.key, index);
                let hovered =
                    is_spot_hovered(env.hovered_spot.as_ref(), ACTION_GROUP_TOOL_ROW, &payload);
                let expanded_l2 = open && ui_state.group_tool_expanded(*index);
                let row_start = lines.len();
                let tool_rows = build_tool_row_lines(
                    cfg,
                    entries,
                    *index,
                    align,
                    expanded_l2,
                    hovered,
                    pad,
                    width_usize,
                    env,
                    theme,
                    icons,
                    ascii,
                );
                let row_count = tool_rows.len();
                lines.extend(tool_rows);
                for offset in 0..row_count {
                    spots.push(make_spot(
                        row_start + offset,
                        pad,
                        width_usize.max(pad + 1),
                        ACTION_GROUP_TOOL_ROW,
                        payload.clone(),
                        TuiHoverBand::FullLine,
                    ));
                }

                if expanded_l2 {
                    let body_col = command_column(name, icons, align);
                    let body_width = width_usize
                        .saturating_sub(pad + GUTTER_CELLS + body_col)
                        .max(8);
                    if let Some(rendered) = host.render_tool_body(*index, body_width, true, true) {
                        let body_pad = " ".repeat(body_col);
                        let body_base_line = lines.len();
                        let col_shift = pad + GUTTER_CELLS + body_col;
                        if let Some(att) = host.transform_attachments(
                            rendered.host_attachments,
                            AttachmentTransform {
                                max_cols: Some(width_usize.saturating_sub(col_shift)),
                                row_offset: body_base_line,
                                col_offset: col_shift,
                                ..AttachmentTransform::default()
                            },
                        ) {
                            attachment_parts.push(att);
                        }
                        for mut spot in rendered.spots {
                            spot.line += body_base_line;
                            spot.col_start += col_shift;
                            spot.col_end += col_shift;
                            spots.push(spot);
                        }
                        for (line_idx, body_line) in rendered.lines.into_iter().enumerate() {
                            let mut row = Vec::with_capacity(body_line.spans.len() + 3);
                            if !pad_str.is_empty() {
                                row.push(Span::raw(pad_str.clone()));
                            }
                            row.push(Span::styled(gutter_normal, gutter_style));
                            row.push(Span::raw(body_pad.clone()));
                            row.extend(body_line.spans);
                            let is_fold_hovered = spots.iter().any(|s| {
                                s.line == body_base_line + line_idx
                                    && s.action_id == ACTION_NESTED_FOLD_ROW
                                    && env.hovered_spot.as_ref() == Some(&s.key())
                            });
                            if is_fold_hovered {
                                lines.push(hover_band_line(Line::from(row), width_usize, theme));
                            } else if line_width(&Line::from(row.clone())) > width_usize {
                                lines.push(Line::from(clip_spans_to_width(
                                    row,
                                    width_usize,
                                    ascii,
                                )));
                            } else {
                                lines.push(Line::from(row));
                            }
                        }
                    }
                }

                if let Some(notices) = anchored_by_tool.get(id.as_str()) {
                    let body_col = command_column(name, icons, align);
                    let prefix = format!("{pad_str}{gutter_normal}{}", " ".repeat(body_col));
                    let base_line = lines.len();
                    let (n_lines, n_spots, n_attachments) = render_anchored_notice_rows(
                        ui_state,
                        cfg,
                        notices,
                        !open,
                        &prefix,
                        pad,
                        width_usize,
                        env,
                        host,
                    );
                    if let Some(att) = host.transform_attachments(
                        n_attachments,
                        AttachmentTransform {
                            row_offset: base_line,
                            ..AttachmentTransform::default()
                        },
                    ) {
                        attachment_parts.push(att);
                    }
                    for mut s in n_spots {
                        s.line += base_line;
                        spots.push(s);
                    }
                    lines.extend(n_lines);
                }
            }
        }
    }

    (
        RenderedBlock {
            transcript_index: group.tool_indices.first().copied(),
            extension_index: None,
            group_key: Some(group.key.clone()),
            lines: Arc::new(lines),
            spots: Arc::new(spots),
            background_spans: Arc::new(Vec::new()),
            is_prompt_boundary: false,
            working: false,
            gap_before: None,
            host_attachments: host.merge_attachments(attachment_parts),
        },
        next_repaint,
    )
}

/// Scans `entries` starting at `start` to collect a contiguous [`ToolGroup`].
pub(crate) fn collect_tool_group(
    cfg: &TidyConfig,
    entries: &[TranscriptEntry],
    start: usize,
) -> (Option<ToolGroup>, usize) {
    let mut group_entries = Vec::new();
    let mut tool_indices = Vec::new();
    let mut member_indices = Vec::new();
    let mut cursor = start;

    while cursor < entries.len() {
        let entry = &entries[cursor];
        if is_hidden_job_notification(cfg, entry)
            || matches!(
                entry.kind,
                TranscriptEntryKind::Custom {
                    is_message: false,
                    ..
                }
            )
        {
            member_indices.push(cursor);
            cursor += 1;
            continue;
        }
        match &entry.kind {
            TranscriptEntryKind::Tool { .. } if !is_pinned_tool(cfg, entry) => {
                tool_indices.push(cursor);
                member_indices.push(cursor);
                group_entries.push(GroupEntry::Tool { index: cursor });
                cursor += 1;
            }
            TranscriptEntryKind::Assistant { .. } => {
                let role =
                    classify_assistant(entry, entries.get(cursor + 1), !tool_indices.is_empty());
                if role == AssistantRole::Carrier {
                    let runs = thinking_runs(entry);
                    member_indices.push(cursor);
                    group_entries.push(GroupEntry::Carrier {
                        index: cursor,
                        runs,
                    });
                    cursor += 1;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }

    if tool_indices.is_empty() {
        return (None, start);
    }
    let first_tool_idx = tool_indices[0];
    let key = match &entries[first_tool_idx].kind {
        TranscriptEntryKind::Tool { id, .. } => id.as_str().to_string(),
        _ => format!("group:{first_tool_idx}"),
    };
    (
        Some(ToolGroup {
            key,
            entries: group_entries,
            tool_indices,
            member_indices,
        }),
        cursor,
    )
}

pub(crate) fn next_group_is_open(
    ui_state: &TidyUiState,
    cfg: &TidyConfig,
    entries: &[TranscriptEntry],
    start: usize,
) -> bool {
    let (group, _) = collect_tool_group(cfg, entries, start);
    group.is_some_and(|g| ui_state.group_is_open(&g.key, cfg.group_open))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortens_cd_prefix_and_preserves_dot_paths() {
        assert_eq!(
            shorten_cd("cd ~/Projects/fork/pi/pi-tidy && rg x"),
            "cd …/pi-tidy && rg x"
        );
        assert_eq!(shorten_cd("cd \"/tmp/long/dir\"; ls"), "cd …/dir; ls");
        assert_eq!(shorten_cd("cd .. && ls"), "cd .. && ls");
        assert_eq!(shorten_cd("cd /tmp && ls"), "cd /tmp && ls");
        assert_eq!(shorten_cd("echo hi"), "echo hi");
    }

    #[test]
    fn summarizes_builtin_tool_results_and_silent_failures() {
        assert_eq!(
            summarize_result(
                "bash",
                &TranscriptToolState::Succeeded,
                Some("a\nb\n"),
                None
            ),
            "2 lines"
        );
        assert_eq!(
            summarize_result(
                "bash",
                &TranscriptToolState::Succeeded,
                Some("(no output)"),
                None
            ),
            "no output"
        );
        assert_eq!(
            summarize_result(
                "bash",
                &TranscriptToolState::Failed("Command exited with code 2".into()),
                Some(""),
                None
            ),
            "exit 2"
        );
        assert!(is_silent_failure(
            &TranscriptToolState::Failed("exit 1".into()),
            Some("Command exited with code 1"),
            None
        ));
        assert!(!is_silent_failure(
            &TranscriptToolState::Failed("exit 1".into()),
            Some("permission denied\nCommand exited with code 1"),
            None
        ));
        assert_eq!(
            summarize_result(
                "grep",
                &TranscriptToolState::Succeeded,
                Some("No matches found"),
                None
            ),
            "no matches"
        );
        assert_eq!(
            summarize_result(
                "ls",
                &TranscriptToolState::Succeeded,
                Some("(empty directory)"),
                None
            ),
            "empty"
        );
    }

    #[test]
    fn preview_text_tail_snaps_to_word_boundary() {
        let p = preview_text("alpha beta gamma delta epsilon", 16, true, false);
        assert!(p.starts_with('…'), "{p}");
        assert!(p.contains("epsilon"), "{p}");
        assert!(UnicodeWidthStr::width(p.as_str()) <= 16, "{p}");
    }
}
