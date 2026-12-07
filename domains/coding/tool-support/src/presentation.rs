//! Shared, frontend-agnostic [`Presentation`] helpers for built-in coding tools.
//!
//! Pure data helpers built strictly on [`pi_plugin`] presentation IR—zero terminal, ANSI,
//! or Ratatui dependencies—so every coding tool plugin (`read`, `write`, `edit`, `hashline_edit`,
//! `bash`, `powershell`, `grep`, `find`, `ls`) owns its own [`pi_plugin::ToolPresenter`] while
//! sharing consistent path formatting, truncation warnings, preview budgets, and theme slots.

use std::path::Path;

use pi_plugin::{
    FrameStyle, Presentation, PresentationDensity, SemanticColor, StyleColor,
    ToolPresentationContext, ViewBlock, ViewLine, ViewSpan, ViewStyle,
};
use serde_json::Value;

pub const DEFAULT_MAX_LINES: u64 = 2_000;
pub const DEFAULT_MAX_BYTES: u64 = 50 * 1024;

pub const BASH_PREVIEW_LINES: usize = 5;
pub const BASH_COMPACT_PREVIEW_LINES: usize = 3;
pub const WRITE_PREVIEW_LINES: usize = 10;
pub const WRITE_COMPACT_PREVIEW_LINES: usize = 5;
pub const GREP_PREVIEW_LINES: usize = 15;
pub const GREP_COMPACT_PREVIEW_LINES: usize = 8;
pub const FIND_PREVIEW_LINES: usize = 20;
pub const FIND_COMPACT_PREVIEW_LINES: usize = 10;
pub const LS_PREVIEW_LINES: usize = 20;
pub const LS_COMPACT_PREVIEW_LINES: usize = 10;

/// Returns the collapsed preview line budget for the active [`PresentationDensity`].
pub const fn preview_limit(
    comfortable: usize,
    compact: usize,
    density: PresentationDensity,
) -> usize {
    match density {
        PresentationDensity::Comfortable => comfortable,
        PresentationDensity::Compact => compact,
    }
}

/// Theme-customizable tool title span (defaults to bold [`SemanticColor::ToolTitle`]).
pub fn tool_title_span(label: impl Into<String>) -> ViewSpan {
    ViewSpan::styled(
        label,
        ViewStyle::slot("tool.title", SemanticColor::ToolTitle).bold(),
    )
}

/// Theme-customizable path span (defaults to [`SemanticColor::Accent`]).
pub fn tool_path_style() -> ViewStyle {
    ViewStyle::slot("tool.path", SemanticColor::Accent)
}

/// Theme-customizable pattern span (defaults to [`SemanticColor::Accent`]).
pub fn tool_pattern_style() -> ViewStyle {
    ViewStyle::slot("tool.pattern", SemanticColor::Accent)
}

/// Theme-customizable shell prompt/command style (defaults to bold [`SemanticColor::ToolTitle`]).
pub fn tool_shell_prompt_style() -> ViewStyle {
    ViewStyle::slot("tool.shell.prompt", SemanticColor::ToolTitle).bold()
}

/// Theme-customizable line-range badge style (defaults to [`SemanticColor::Warning`]).
pub fn tool_line_range_style() -> ViewStyle {
    ViewStyle::slot("tool.lineRange", SemanticColor::Warning)
}

/// Returns a boxed [`FrameStyle`] tinted with the given semantic background color.
pub const fn boxed_bg(bg: SemanticColor) -> FrameStyle {
    FrameStyle::Boxed {
        bg: Some(StyleColor::semantic(bg)),
    }
}

/// Standard boxed frame matching Pi's pending/error/success tool background semantics.
pub fn tool_frame_for_ctx(ctx: &ToolPresentationContext<'_>) -> FrameStyle {
    let bg = if ctx.is_partial() {
        SemanticColor::ToolPendingBg
    } else if ctx.is_error {
        SemanticColor::ToolErrorBg
    } else {
        SemanticColor::ToolSuccessBg
    };
    boxed_bg(bg)
}

/// Empty separator line block inside a card body.
pub fn blank_line_block() -> ViewBlock {
    ViewBlock::Line(ViewLine::default())
}

/// Reads an optional string tool argument, distinguishing missing (`None`), null (`Some(Ok(""))`),
/// valid string (`Some(Ok(s))`), and invalid non-string type (`Some(Err(()))`).
pub fn arg_str<'a>(args: &'a Value, key: &str) -> Option<Result<&'a str, ()>> {
    let val = args.get(key)?;
    if val.is_null() {
        return Some(Ok(""));
    }
    match val.as_str() {
        Some(s) => Some(Ok(s)),
        None => Some(Err(())),
    }
}

/// Strips carriage returns so CRLF output renders cleanly across frontends.
pub fn normalize_display_text(text: &str) -> String {
    text.replace('\r', "")
}

/// Replaces literal tabs with three spaces for deterministic single-line headers.
pub fn replace_tabs(text: &str) -> String {
    text.replace('\t', "   ")
}

/// Trims trailing whitespace-empty lines without modifying leading or interior lines.
pub fn trim_trailing_blank_lines(text: &str) -> String {
    let normalized = normalize_display_text(text);
    let mut lines: Vec<&str> = normalized.split('\n').collect();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

/// Replaces a leading `$HOME` prefix with `~` for readable display paths.
pub fn shorten_home_path(raw: &str) -> String {
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
        && let Some(suffix) = raw.strip_prefix(&home)
        && (suffix.is_empty() || suffix.starts_with('/'))
    {
        return if suffix.is_empty() {
            "~".to_string()
        } else {
            format!("~{suffix}")
        };
    }
    raw.to_string()
}

/// Formats `raw` relative to `cwd` when inside `cwd`, otherwise shortens `$HOME` to `~`.
pub fn format_path_relative_or_short(raw: &str, cwd: &str) -> String {
    let raw_path = Path::new(raw);
    let cwd_path = Path::new(cwd);
    if raw_path.is_absolute()
        && let Ok(rel) = raw_path.strip_prefix(cwd_path)
    {
        let rel_str = rel.to_string_lossy();
        if !rel_str.is_empty() {
            return rel_str.into_owned();
        }
        return ".".to_string();
    }
    shorten_home_path(raw)
}

/// Renders path argument spans with invalid-arg / fallback handling.
pub fn tool_path_spans(
    raw: Option<Result<&str, ()>>,
    cwd: &str,
    empty_fallback: Option<&str>,
) -> Vec<ViewSpan> {
    match raw {
        Some(Err(())) => vec![ViewSpan::styled(
            "[invalid arg]",
            ViewStyle::semantic(SemanticColor::Error),
        )],
        Some(Ok(s)) if !s.is_empty() => {
            let display = format_path_relative_or_short(s, cwd);
            vec![ViewSpan::styled(display, tool_path_style())]
        }
        _ => {
            if let Some(fallback) = empty_fallback {
                vec![ViewSpan::styled(fallback, tool_path_style())]
            } else {
                vec![ViewSpan::styled(
                    "...",
                    ViewStyle::semantic(SemanticColor::ToolOutput),
                )]
            }
        }
    }
}

/// Classifies well-known Pi resource reads (`SKILL.md`, `AGENTS.md`, `CLAUDE.md`, `docs/*`)
/// for compact collapsed display.
pub fn classify_compact_read(raw_path: &str, cwd: &str) -> Option<(&'static str, String)> {
    if raw_path.is_empty() {
        return None;
    }
    let resolved = if Path::new(raw_path).is_absolute() {
        Path::new(raw_path).to_path_buf()
    } else {
        Path::new(cwd).join(raw_path)
    };
    let file_name = resolved.file_name()?.to_str()?;
    if file_name == "SKILL.md" {
        let label = resolved
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("SKILL.md")
            .to_string();
        return Some(("skill", label));
    }
    if matches!(
        file_name,
        "AGENTS.override.md" | "AGENTS.md" | "AGENTS.MD" | "CLAUDE.md" | "CLAUDE.MD"
    ) {
        return Some((
            "resource",
            format_path_relative_or_short(&resolved.to_string_lossy(), cwd),
        ));
    }
    let rel_posix =
        format_path_relative_or_short(&resolved.to_string_lossy(), cwd).replace('\\', "/");
    if rel_posix == "README.md"
        || rel_posix.starts_with("docs/")
        || rel_posix.starts_with("examples/")
    {
        return Some(("docs", rel_posix));
    }
    None
}

fn parse_line_number(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    if let Some(f) = value.as_f64()
        && f.is_finite()
        && f >= 0.0
    {
        return Some(f as u64);
    }
    if let Some(s) = value.as_str() {
        return s.trim().parse::<u64>().ok();
    }
    None
}

/// Formats Pi's `offset`/`limit` read range suffix (`:10`, `:10-29`, or empty).
pub fn format_read_line_range(offset: Option<&Value>, limit: Option<&Value>) -> String {
    let offset_none = offset.is_none_or(Value::is_null);
    let limit_none = limit.is_none_or(Value::is_null);
    if offset_none && limit_none {
        return String::new();
    }
    let start = if offset_none {
        1
    } else {
        let Some(n) = parse_line_number(offset) else {
            return String::new();
        };
        n
    };
    if limit_none {
        return format!(":{start}");
    }
    let Some(count) = parse_line_number(limit) else {
        return String::new();
    };
    let end = start.saturating_add(count).saturating_sub(1);
    if end > 0 {
        format!(":{start}-{end}")
    } else {
        format!(":{start}")
    }
}

/// Extracts joined text blocks from `ctx.render_result`, falling back to `ctx.fallback_output`.
pub fn extract_result_text(ctx: &ToolPresentationContext<'_>) -> String {
    if let Some(res) = ctx.render_result
        && let Some(blocks) = res.get("content").and_then(Value::as_array)
    {
        let mut texts = Vec::new();
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("text")
                && let Some(text) = block.get("text").and_then(Value::as_str)
            {
                texts.push(normalize_display_text(text));
            }
        }
        return texts.join("\n");
    }
    ctx.fallback_output
        .map(normalize_display_text)
        .unwrap_or_default()
}

/// Extracts displayable error text from `ctx.render_result` or `ctx.error_message`.
pub fn extract_error_text(ctx: &ToolPresentationContext<'_>) -> String {
    let from_result = extract_result_text(ctx);
    if !from_result.trim().is_empty() {
        return from_result.trim().to_string();
    }
    ctx.error_message
        .map(|err| normalize_display_text(err).trim().to_string())
        .unwrap_or_default()
}

/// Appends an error paragraph block preceded by a blank line.
pub fn push_error_block(body: &mut Vec<ViewBlock>, text: &str) {
    let normalized = normalize_display_text(text);
    if normalized.is_empty() {
        return;
    }
    body.push(blank_line_block());
    body.push(ViewBlock::Paragraph {
        text: normalized,
        style: ViewStyle::semantic(SemanticColor::Error),
        max_lines: None,
        tail: false,
    });
}

/// Appends any image content blocks present in `render_result.content`.
pub fn push_result_images(body: &mut Vec<ViewBlock>, render_result: Option<&Value>) {
    let Some(blocks) = render_result
        .and_then(|v| v.get("content"))
        .and_then(Value::as_array)
    else {
        return;
    };
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        let mime_type = block
            .get("mimeType")
            .or_else(|| block.get("mime_type"))
            .and_then(Value::as_str)
            .unwrap_or("image/png")
            .to_string();
        if let Some(data) = block.get("data").and_then(Value::as_str)
            && !data.is_empty()
        {
            body.push(ViewBlock::Image {
                alt: mime_type.clone(),
                mime_type,
                data: data.to_string(),
            });
        }
    }
}

/// Builds `... (N more lines, <hint> to expand)` line matching Pi's built-in tools.
pub fn more_lines_hint(remaining: usize, expand_hint: &str) -> ViewLine {
    ViewLine::new(vec![
        ViewSpan::styled(
            format!("... ({remaining} more lines, "),
            ViewStyle::semantic(SemanticColor::Muted),
        ),
        ViewSpan::styled(expand_hint, ViewStyle::semantic(SemanticColor::Dim)),
        ViewSpan::styled(" to expand)", ViewStyle::semantic(SemanticColor::Muted)),
    ])
}

/// Builds `... (N more lines, M total, <hint> to expand)` line matching Pi's `write` tool.
pub fn more_lines_with_total_hint(remaining: usize, total: usize, expand_hint: &str) -> ViewLine {
    ViewLine::new(vec![
        ViewSpan::styled(
            format!("... ({remaining} more lines, {total} total, "),
            ViewStyle::semantic(SemanticColor::Muted),
        ),
        ViewSpan::styled(expand_hint, ViewStyle::semantic(SemanticColor::Dim)),
        ViewSpan::styled(" to expand)", ViewStyle::semantic(SemanticColor::Muted)),
    ])
}

/// Appends either an error paragraph or head-truncated text output preview + expand hint.
pub fn push_preview_or_error(
    body: &mut Vec<ViewBlock>,
    ctx: &ToolPresentationContext<'_>,
    limit: usize,
) {
    if ctx.is_error {
        let err = extract_error_text(ctx);
        if !err.is_empty() {
            push_error_block(body, &err);
        }
        return;
    }
    let output = extract_result_text(ctx);
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return;
    }
    let raw_lines: Vec<&str> = trimmed.split('\n').collect();
    let max_lines = if ctx.expanded { raw_lines.len() } else { limit };
    let kept = raw_lines
        .iter()
        .take(max_lines)
        .copied()
        .collect::<Vec<_>>();
    body.push(blank_line_block());
    body.push(ViewBlock::Paragraph {
        text: kept.join("\n"),
        style: ViewStyle::semantic(SemanticColor::ToolOutput),
        max_lines: None,
        tail: false,
    });
    if raw_lines.len() > max_lines {
        body.push(ViewBlock::Line(more_lines_hint(
            raw_lines.len() - max_lines,
            ctx.expand_hint,
        )));
    }
}

/// Formats byte sizes (`B`, `KB`, `MB`) matching Pi's truncation banners.
pub fn format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{}KB", bytes / 1024)
    } else {
        format!("{bytes}B")
    }
}

/// Formats tool durations (`1.4s`, `2m 5s`, `1h 3m 2s`) matching Pi's shell cards.
pub fn format_tool_duration(ms: f64) -> String {
    let seconds = (ms / 1000.0).max(0.0);
    if seconds < 60.0 {
        return format!("{seconds:.1}s");
    }
    let total_seconds = seconds.floor() as u64;
    let minutes = total_seconds / 60;
    let rem = total_seconds % 60;
    if minutes < 60 {
        return format!("{minutes}m {rem}s");
    }
    format!("{}h {}m {rem}s", minutes / 60, minutes % 60)
}

/// Shared [`Presentation`] builder for `edit` and `hashline_edit` tool cards.
pub fn present_edit_tool(ctx: &ToolPresentationContext<'_>) -> Presentation {
    let raw_path = arg_str(ctx.args, "file_path")
        .or_else(|| arg_str(ctx.args, "path"))
        .or(ctx.fallback_detail.map(Ok));

    let mut header_spans = vec![tool_title_span(ctx.tool_name), ViewSpan::raw(" ")];
    header_spans.extend(tool_path_spans(raw_path, ctx.cwd, None));
    let header = ViewLine::new(header_spans);

    let mut frame = tool_frame_for_ctx(ctx);
    let mut body = Vec::new();

    let settled_diff = (!ctx.is_error)
        .then(|| {
            ctx.details()
                .and_then(|details| details.get("diff"))
                .and_then(Value::as_str)
                .filter(|diff| !diff.is_empty())
        })
        .flatten();
    let first_changed_line = ctx
        .details()
        .and_then(|details| details.get("firstChangedLine"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok());

    if let Some(diff_text) = settled_diff {
        let file_path = arg_str(ctx.args, "file_path")
            .or_else(|| arg_str(ctx.args, "path"))
            .and_then(Result::ok)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        frame = boxed_bg(SemanticColor::ToolSuccessBg);
        body.push(blank_line_block());
        body.push(ViewBlock::Diff {
            diff: diff_text.to_string(),
            first_changed_line,
            file_path,
            max_lines: None,
            context_lines: None,
            split: None,
            split_min_width: None,
            show_expand_hint: None,
        });
        push_result_images(&mut body, ctx.render_result);
        return Presentation {
            frame,
            icon: None,
            header,
            body,
            footer: None,
            collapsible: true,
        };
    }

    if let Some(preview) = ctx.preview {
        if let Some(preview_diff) = preview
            .get("diff")
            .and_then(Value::as_str)
            .filter(|d| !d.is_empty())
            && !ctx.is_error
        {
            let file_path = arg_str(ctx.args, "file_path")
                .or_else(|| arg_str(ctx.args, "path"))
                .and_then(Result::ok)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            frame = boxed_bg(SemanticColor::ToolSuccessBg);
            body.push(blank_line_block());
            body.push(ViewBlock::Diff {
                diff: preview_diff.to_string(),
                first_changed_line: None,
                file_path,
                max_lines: None,
                context_lines: None,
                split: None,
                split_min_width: None,
                show_expand_hint: None,
            });
            push_result_images(&mut body, ctx.render_result);
            return Presentation {
                frame,
                icon: None,
                header,
                body,
                footer: None,
                collapsible: true,
            };
        }
        if let Some(preview_err) = preview.get("error").and_then(Value::as_str) {
            frame = boxed_bg(SemanticColor::ToolErrorBg);
            push_error_block(&mut body, preview_err);
            if ctx.is_error {
                let result_err = extract_error_text(ctx);
                if !result_err.is_empty() && result_err != preview_err {
                    push_error_block(&mut body, &result_err);
                }
            }
            push_result_images(&mut body, ctx.render_result);
            return Presentation {
                frame,
                icon: None,
                header,
                body,
                footer: None,
                collapsible: true,
            };
        }
    }

    if ctx.is_error {
        let err = extract_error_text(ctx);
        if !err.is_empty() {
            push_error_block(&mut body, &err);
        }
    }

    push_result_images(&mut body, ctx.render_result);
    Presentation {
        frame,
        icon: None,
        header,
        body,
        footer: None,
        collapsible: true,
    }
}

/// Shared [`Presentation`] builder for `bash` (`$`) and `powershell` (`PS>`) tool cards.
pub fn present_shell_tool(ctx: &ToolPresentationContext<'_>, prompt: &str) -> Presentation {
    let command_arg = arg_str(ctx.args, "command").or(ctx.fallback_detail.map(Ok));
    let mut header_spans = Vec::new();
    match command_arg {
        Some(Err(())) => {
            header_spans.push(ViewSpan::styled(
                format!("{prompt} "),
                tool_shell_prompt_style(),
            ));
            header_spans.push(ViewSpan::styled(
                "[invalid arg]",
                ViewStyle::semantic(SemanticColor::Error),
            ));
        }
        Some(Ok(cmd)) if !cmd.is_empty() => {
            header_spans.push(ViewSpan::styled(
                format!("{prompt} {}", replace_tabs(&normalize_display_text(cmd))),
                tool_shell_prompt_style(),
            ));
        }
        _ => {
            header_spans.push(ViewSpan::styled(
                format!("{prompt} "),
                tool_shell_prompt_style(),
            ));
            header_spans.push(ViewSpan::styled(
                "...",
                ViewStyle::semantic(SemanticColor::ToolOutput),
            ));
        }
    }
    if let Some(timeout) = ctx.args.get("timeout").and_then(Value::as_u64) {
        header_spans.push(ViewSpan::styled(
            format!(" (timeout {timeout}s)"),
            ViewStyle::semantic(SemanticColor::Muted),
        ));
    }

    let details = ctx.details();
    let truncation = details.and_then(|d| d.get("truncation"));
    let is_truncated = truncation
        .and_then(|t| t.get("truncated"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let full_output_path = details
        .and_then(|d| d.get("fullOutputPath"))
        .and_then(Value::as_str);
    let full_output_error = details
        .and_then(|d| d.get("fullOutputError"))
        .and_then(Value::as_str);

    let mut output = extract_result_text(ctx);
    let footer_marker = full_output_path.or(full_output_error);
    if !ctx.is_partial()
        && is_truncated
        && let Some(marker) = footer_marker
        && output.trim_end().ends_with(']')
    {
        let trimmed_end = output.trim_end();
        if let Some(footer_start) = trimmed_end.rfind("\n\n[")
            && trimmed_end[footer_start..].contains(marker)
        {
            output = trimmed_end[..footer_start].trim_end().to_string();
        }
    }

    let mut body = Vec::new();
    let trimmed = output.trim();
    let preview_lines = preview_limit(
        BASH_PREVIEW_LINES,
        BASH_COMPACT_PREVIEW_LINES,
        ctx.preferences.density,
    );
    if !trimmed.is_empty() {
        body.push(blank_line_block());
        // Match legacy/pi bash.ts: output uses ToolOutput even on error (ToolErrorBg signals error).
        body.push(ViewBlock::Paragraph {
            text: trimmed.to_string(),
            style: ViewStyle::semantic(SemanticColor::ToolOutput),
            max_lines: (!ctx.expanded).then_some(preview_lines),
            tail: !ctx.expanded,
        });
    } else if ctx.is_error {
        let error_text = extract_error_text(ctx);
        if !error_text.is_empty() {
            push_error_block(&mut body, &error_text);
        }
    }

    if is_truncated || full_output_path.is_some() || full_output_error.is_some() {
        let mut warnings = Vec::new();
        if let Some(path) = full_output_path {
            warnings.push(format!("Full output: {path}"));
        } else if let Some(err) = full_output_error {
            warnings.push(format!("Could not save the full output: {err}"));
        }
        if is_truncated && let Some(truncation) = truncation {
            let output_lines = truncation
                .get("outputLines")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if truncation.get("truncatedBy").and_then(Value::as_str) == Some("lines") {
                let total_lines = truncation
                    .get("totalLines")
                    .and_then(Value::as_u64)
                    .unwrap_or(output_lines);
                warnings.push(format!(
                    "Truncated: showing {output_lines} of {total_lines} lines"
                ));
            } else {
                let max_bytes = truncation
                    .get("maxBytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_MAX_BYTES);
                warnings.push(format!(
                    "Truncated: {output_lines} lines shown ({} limit)",
                    format_size(max_bytes)
                ));
            }
        }
        if !warnings.is_empty() {
            body.push(blank_line_block());
            body.push(ViewBlock::Line(ViewLine::new(vec![ViewSpan::styled(
                format!("[{}]", warnings.join(". ")),
                ViewStyle::semantic(SemanticColor::Warning),
            )])));
        }
    }

    if let Some(ms) = ctx.duration_ms {
        let prefix = if ctx.is_partial() { "Elapsed" } else { "Took" };
        body.push(blank_line_block());
        body.push(ViewBlock::Line(ViewLine::new(vec![ViewSpan::styled(
            format!("{prefix} {}", format_tool_duration(ms)),
            ViewStyle::semantic(SemanticColor::Muted),
        )])));
    }

    push_result_images(&mut body, ctx.render_result);
    Presentation {
        frame: tool_frame_for_ctx(ctx),
        icon: None,
        header: ViewLine::new(header_spans),
        body,
        footer: None,
        collapsible: true,
    }
}
