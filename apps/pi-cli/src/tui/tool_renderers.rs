//! Dedicated presentation for Pi's built-in coding tools (`edit`, `hashline_edit`, `write`,
//! `bash`, `powershell`, `read`, `grep`, `find`, `ls`), generic fallback tools, and `!`/`!!` shell blocks.
//!
//! Ported from `legacy/pi/packages/coding-agent/src/core/tools/renderers/*` and
//! `legacy/pi/packages/coding-agent/src/modes/interactive/components/{tool-execution,bash-execution}.ts`.

#![allow(dead_code)]

use std::path::Path;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use crate::markdown::highlight::{self, TokenClass};

use super::diff::{render_diff_lines_with_width, replace_tabs};
use super::theme::{BgToken, FgToken, Theme};
use super::{ShellState, ToolState};

const BASH_PREVIEW_LINES: usize = 5;
const SHELL_CARD_PREVIEW_LINES: usize = 20;
const FALLBACK_PREVIEW_LINES: usize = 10;
const WRITE_PREVIEW_LINES: usize = 10;
const READ_PREVIEW_LINES: usize = 10;
const GREP_PREVIEW_LINES: usize = 15;
const FIND_PREVIEW_LINES: usize = 20;
const LS_PREVIEW_LINES: usize = 20;
const DEFAULT_MAX_LINES: u64 = 2_000;
const DEFAULT_MAX_BYTES: u64 = 50 * 1024;
const COLLAPSED_ARGS_CHARS: usize = 100;

#[derive(Clone, Debug)]
pub(crate) struct RenderedCard {
    pub(crate) lines: Vec<Line<'static>>,
    pub(crate) background: Option<Color>,
    pub(crate) images: Vec<crate::markdown::RenderedImage>,
}

pub(crate) struct ToolRenderInput<'a> {
    pub(crate) name: &'a str,
    pub(crate) args: &'a Value,
    pub(crate) fallback_detail: Option<&'a str>,
    pub(crate) fallback_output: Option<&'a str>,
    pub(crate) render_result: Option<&'a Value>,
    pub(crate) edit_preview: Option<&'a Result<String, String>>,
    pub(crate) state: &'a ToolState,
    pub(crate) expanded: bool,
    pub(crate) expand_key_hint: &'a str,
    pub(crate) cwd: &'a str,
    pub(crate) output_pad: usize,
    pub(crate) max_width: Option<u16>,
    pub(crate) elapsed_ms: Option<f64>,
    pub(crate) theme: &'a Theme,
}

pub(crate) fn render_tool_card(input: ToolRenderInput<'_>) -> RenderedCard {
    render_tool_card_with_images(input, false)
}

pub(crate) fn render_tool_card_with_images(
    input: ToolRenderInput<'_>,
    show_images: bool,
) -> RenderedCard {
    let pad = " ".repeat(input.output_pad);
    let is_partial = matches!(input.state, ToolState::Pending | ToolState::Running);
    let is_error = matches!(input.state, ToolState::Failed(_));
    let mut bg_token = if is_partial {
        BgToken::ToolPendingBg
    } else if is_error {
        BgToken::ToolErrorBg
    } else {
        BgToken::ToolSuccessBg
    };

    let is_diff_tool = matches!(input.name, "edit" | "hashline_edit");
    let mut body = match input.name {
        "edit" | "hashline_edit" => render_edit_tool(&input, &pad, is_error, &mut bg_token),
        "write" => render_write_tool(&input, &pad, is_error),
        "bash" => render_shell_tool(&input, "$", &pad, is_partial, is_error),
        "powershell" => render_shell_tool(&input, "PS>", &pad, is_partial, is_error),
        "read" => render_read_tool(&input, &pad, is_error),
        "grep" => render_grep_tool(&input, &pad, is_error),
        "find" => render_find_tool(&input, &pad, is_error),
        "ls" => render_ls_tool(&input, &pad, is_error),
        _ => render_fallback_tool(&input, &pad, is_error),
    };

    if !is_diff_tool
        && let Some(max_width) = input.max_width
        && max_width > 0
        && input.output_pad > 0
    {
        body = wrap_padded_card_lines(body, usize::from(max_width), input.output_pad);
    }

    // Match legacy/pi Box(paddingX = outputPad, paddingY = 1)
    let mut framed = Vec::with_capacity(body.len() + 2);
    framed.push(Line::default());
    framed.append(&mut body);

    let mut images = Vec::new();
    let result_images = extract_result_images(input.render_result);
    if !result_images.is_empty() {
        const TOOL_IMAGE_ROWS: u16 = 10;
        for (mime, data) in result_images {
            let line_idx = framed.len();
            let height = if show_images { TOOL_IMAGE_ROWS } else { 1 };
            images.push(crate::markdown::RenderedImage {
                line: line_idx,
                height,
                url: format!("data:{mime};base64,{data}"),
                alt: mime.clone(),
            });
            framed.push(Line::from(vec![
                Span::raw(pad.clone()),
                Span::styled(format!("[image: {mime}]"), input.theme.fg(FgToken::Dim)),
            ]));
            for _ in 1..height {
                framed.push(Line::default());
            }
        }
    }

    framed.push(Line::default());

    RenderedCard {
        lines: framed,
        background: input.theme.bg_color(bg_token),
        images,
    }
}

fn extract_result_images(render_result: Option<&Value>) -> Vec<(String, String)> {
    let Some(blocks) = render_result
        .and_then(|v| v.get("content"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        let mime = block
            .get("mimeType")
            .or_else(|| block.get("mime_type"))
            .and_then(Value::as_str)
            .unwrap_or("image/png");
        if let Some(data) = block.get("data").and_then(Value::as_str)
            && !data.is_empty()
        {
            out.push((mime.to_string(), data.to_string()));
        }
    }
    out
}

fn wrap_padded_card_lines(
    lines: Vec<Line<'static>>,
    total_width: usize,
    pad: usize,
) -> Vec<Line<'static>> {
    let prefix = " ".repeat(pad);
    let stripped: Vec<Line<'static>> = lines
        .into_iter()
        .map(|mut line| {
            if let Some(first) = line.spans.first_mut()
                && first.style == Style::default()
                && first.content.as_ref() == prefix.as_str()
            {
                line.spans.remove(0);
            }
            line
        })
        .collect();
    crate::markdown::render::wrap_lines_with_padding(stripped, total_width, pad)
}

/// Truncates styled lines to the last `max_visual_lines` wrapped visual lines,
/// returning `(kept_visual_lines, hidden_visual_line_count)` matching `legacy/pi` `visual-truncate.ts`.
fn visual_truncate_tail(
    lines: Vec<Line<'static>>,
    max_visual_lines: usize,
    total_width: Option<u16>,
    pad: usize,
) -> (Vec<Line<'static>>, usize) {
    let visual = match total_width {
        Some(w) if w > 0 => {
            crate::markdown::render::wrap_lines_with_padding(lines, usize::from(w), pad)
        }
        _ => {
            let prefix = " ".repeat(pad);
            lines
                .into_iter()
                .map(|mut line| {
                    if pad > 0 {
                        line.spans.insert(0, Span::raw(prefix.clone()));
                    }
                    line
                })
                .collect()
        }
    };
    if visual.len() <= max_visual_lines {
        (visual, 0)
    } else {
        let hidden = visual.len() - max_visual_lines;
        (visual.into_iter().skip(hidden).collect(), hidden)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_interactive_shell_card(
    command: &str,
    output: &str,
    excluded_from_context: bool,
    state: &ShellState,
    expanded: bool,
    expand_key_hint: &str,
    output_pad: usize,
    max_width: Option<u16>,
    animation_frame: usize,
    theme: &Theme,
) -> RenderedCard {
    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let pad = " ".repeat(output_pad);
    let color_token = if excluded_from_context {
        FgToken::Dim
    } else {
        FgToken::BashMode
    };
    let border_style = theme.fg(color_token);
    let border_width = usize::from(max_width.unwrap_or(80).max(1));
    let border_line = Line::from(Span::styled("─".repeat(border_width), border_style));

    // Match legacy/pi BashExecutionComponent: borderless bg, top/bottom DynamicBorder, bold `$ cmd`.
    let mut lines = vec![border_line.clone()];
    lines.push(Line::from(vec![
        Span::raw(pad.clone()),
        Span::styled(
            format!("$ {}", replace_tabs(&normalize_display_text(command))),
            border_style.add_modifier(Modifier::BOLD),
        ),
    ]));

    let cleaned = normalize_display_text(output);
    let trimmed = cleaned.trim_end_matches('\n');
    let mut hidden_visual_lines = 0usize;
    let mut total_output_visual_lines = 0usize;
    if !trimmed.is_empty() {
        lines.push(Line::default());
        let styled_lines: Vec<Line<'static>> = trimmed
            .split('\n')
            .map(|line| Line::from(Span::styled(replace_tabs(line), theme.fg(FgToken::Muted))))
            .collect();
        if expanded {
            let wrapped = match max_width {
                Some(w) if w > 0 => crate::markdown::render::wrap_lines_with_padding(
                    styled_lines,
                    usize::from(w),
                    output_pad,
                ),
                _ => styled_lines
                    .into_iter()
                    .map(|mut line| {
                        if output_pad > 0 {
                            line.spans.insert(0, Span::raw(pad.clone()));
                        }
                        line
                    })
                    .collect(),
            };
            total_output_visual_lines = wrapped.len();
            lines.extend(wrapped);
        } else {
            let (kept, hidden) = visual_truncate_tail(
                styled_lines,
                SHELL_CARD_PREVIEW_LINES,
                max_width,
                output_pad,
            );
            hidden_visual_lines = hidden;
            total_output_visual_lines = kept.len() + hidden;
            lines.extend(kept);
        }
    }

    // Status & expand/collapse hints below output (matching bash-execution.ts)
    match state {
        ShellState::Running => {
            let spinner = SPINNER[animation_frame % SPINNER.len()];
            lines.push(Line::default());
            lines.push(Line::from(vec![
                Span::raw(pad.clone()),
                Span::styled(format!("{spinner} "), border_style),
                Span::styled("Running... (esc to cancel)", theme.fg(FgToken::Muted)),
            ]));
        }
        ShellState::Finished {
            exit_code,
            cancelled,
            timed_out,
            truncated,
        } => {
            if *cancelled {
                lines.push(Line::default());
                lines.push(Line::from(vec![
                    Span::raw(pad.clone()),
                    Span::styled("(cancelled)", theme.fg(FgToken::Warning)),
                ]));
            } else if *timed_out {
                lines.push(Line::default());
                lines.push(Line::from(vec![
                    Span::raw(pad.clone()),
                    Span::styled("(timed out)", theme.fg(FgToken::Error)),
                ]));
            } else if let Some(code) = exit_code
                && *code != 0
            {
                lines.push(Line::default());
                lines.push(Line::from(vec![
                    Span::raw(pad.clone()),
                    Span::styled(format!("(exit {code})"), theme.fg(FgToken::Error)),
                ]));
            }
            if *truncated {
                lines.push(Line::default());
                lines.push(Line::from(vec![
                    Span::raw(pad.clone()),
                    Span::styled("[Truncated]", theme.fg(FgToken::Warning)),
                ]));
            }
            if !expanded && hidden_visual_lines > 0 {
                lines.push(Line::from(vec![
                    Span::raw(pad.clone()),
                    Span::styled(
                        format!("... {hidden_visual_lines} more lines ("),
                        theme.fg(FgToken::Muted),
                    ),
                    Span::styled(expand_key_hint.to_string(), theme.fg(FgToken::Dim)),
                    Span::styled(" to expand)", theme.fg(FgToken::Muted)),
                ]));
            } else if expanded && total_output_visual_lines > SHELL_CARD_PREVIEW_LINES {
                lines.push(Line::from(vec![
                    Span::raw(pad.clone()),
                    Span::styled("(", theme.fg(FgToken::Muted)),
                    Span::styled(expand_key_hint.to_string(), theme.fg(FgToken::Dim)),
                    Span::styled(" to collapse)", theme.fg(FgToken::Muted)),
                ]));
            }
        }
        ShellState::Failed(error) => {
            if !error.is_empty() {
                lines.push(Line::default());
                lines.push(Line::from(vec![
                    Span::raw(pad),
                    Span::styled(replace_tabs(error), theme.fg(FgToken::Error)),
                ]));
            }
        }
    }

    lines.push(border_line);

    RenderedCard {
        lines,
        background: None,
        images: Vec::new(),
    }
}

// ============================================================================
// 1. edit & hashline_edit
// ============================================================================

fn render_edit_tool(
    input: &ToolRenderInput<'_>,
    pad: &str,
    is_error: bool,
    bg_token: &mut BgToken,
) -> Vec<Line<'static>> {
    let theme = input.theme;
    let raw_path = arg_str(input.args, "file_path")
        .or_else(|| arg_str(input.args, "path"))
        .or(input.fallback_detail.map(Ok));
    let mut header = vec![
        Span::raw(pad.to_string()),
        Span::styled(
            input.name.to_string(),
            theme.fg(FgToken::ToolTitle).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];
    header.extend(render_tool_path_spans(raw_path, input.cwd, None, theme));

    let mut lines = vec![Line::from(header)];

    let settled_diff = (!is_error)
        .then(|| {
            input
                .render_result
                .and_then(|res| res.get("details"))
                .and_then(|details| details.get("diff"))
                .and_then(Value::as_str)
                .filter(|diff| !diff.is_empty())
        })
        .flatten();

    let diff_max_width = input
        .max_width
        .map(|width| width.saturating_sub(u16::try_from(input.output_pad).unwrap_or(u16::MAX)));

    if let Some(diff_text) = settled_diff {
        *bg_token = BgToken::ToolSuccessBg;
        lines.push(Line::default());
        lines.extend(render_diff_lines_with_width(
            diff_text,
            theme,
            pad,
            diff_max_width,
        ));
        return lines;
    }

    if let Some(preview) = input.edit_preview {
        match preview {
            Ok(preview_diff) if !preview_diff.is_empty() && !is_error => {
                *bg_token = BgToken::ToolSuccessBg;
                lines.push(Line::default());
                lines.extend(render_diff_lines_with_width(
                    preview_diff,
                    theme,
                    pad,
                    diff_max_width,
                ));
                return lines;
            }
            Err(preview_err) => {
                *bg_token = BgToken::ToolErrorBg;
                lines.push(Line::default());
                push_error_block(&mut lines, pad, preview_err, theme);
                if is_error {
                    let result_err = extract_error_text(input);
                    if !result_err.is_empty() && result_err != *preview_err {
                        lines.push(Line::default());
                        push_error_block(&mut lines, pad, &result_err, theme);
                    }
                }
                return lines;
            }
            _ => {}
        }
    }

    if is_error {
        let error_text = extract_error_text(input);
        if !error_text.is_empty() {
            lines.push(Line::default());
            push_error_block(&mut lines, pad, &error_text, theme);
        }
    }

    lines
}

// ============================================================================
// 2. write
// ============================================================================

fn render_write_tool(input: &ToolRenderInput<'_>, pad: &str, is_error: bool) -> Vec<Line<'static>> {
    let theme = input.theme;
    let raw_path = arg_str(input.args, "file_path")
        .or_else(|| arg_str(input.args, "path"))
        .or(input.fallback_detail.map(Ok));
    let path_for_lang = raw_path.as_ref().and_then(|res| res.as_ref().ok()).copied();

    let mut header = vec![
        Span::raw(pad.to_string()),
        Span::styled(
            "write",
            theme.fg(FgToken::ToolTitle).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];
    header.extend(render_tool_path_spans(raw_path, input.cwd, None, theme));
    let mut lines = vec![Line::from(header)];

    match arg_str(input.args, "content") {
        Some(Err(())) => {
            lines.push(Line::default());
            lines.push(Line::from(vec![
                Span::raw(pad.to_string()),
                Span::styled(
                    "[invalid content arg - expected string]",
                    theme.fg(FgToken::Error),
                ),
            ]));
        }
        Some(Ok(file_content)) if !file_content.is_empty() => {
            let mut rendered = highlight_source_lines(file_content, path_for_lang, pad, theme);
            trim_trailing_blank_lines(&mut rendered, pad);
            if !rendered.is_empty() {
                let total = rendered.len();
                let max_lines = if input.expanded {
                    total
                } else {
                    WRITE_PREVIEW_LINES
                };
                lines.push(Line::default());
                lines.extend(rendered.into_iter().take(max_lines));
                if total > max_lines {
                    lines.push(more_lines_with_total_hint(
                        pad,
                        total - max_lines,
                        total,
                        input.expand_key_hint,
                        theme,
                    ));
                }
            }
        }
        _ => {}
    }

    if is_error {
        let error_text = extract_error_text(input);
        if !error_text.is_empty() {
            lines.push(Line::default());
            push_error_block(&mut lines, pad, &error_text, theme);
        }
    }

    lines
}

// ============================================================================
// 3. bash & powershell
// ============================================================================

fn render_shell_tool(
    input: &ToolRenderInput<'_>,
    prompt: &str,
    pad: &str,
    is_partial: bool,
    is_error: bool,
) -> Vec<Line<'static>> {
    let theme = input.theme;
    let command_arg = arg_str(input.args, "command").or(input.fallback_detail.map(Ok));
    let mut header = vec![Span::raw(pad.to_string())];
    match command_arg {
        Some(Err(())) => {
            header.push(Span::styled(
                format!("{prompt} "),
                theme.fg(FgToken::ToolTitle).add_modifier(Modifier::BOLD),
            ));
            header.push(Span::styled("[invalid arg]", theme.fg(FgToken::Error)));
        }
        Some(Ok(cmd)) if !cmd.is_empty() => {
            header.push(Span::styled(
                format!("{prompt} {}", replace_tabs(&normalize_display_text(cmd))),
                theme.fg(FgToken::ToolTitle).add_modifier(Modifier::BOLD),
            ));
        }
        _ => {
            header.push(Span::styled(
                format!("{prompt} "),
                theme.fg(FgToken::ToolTitle).add_modifier(Modifier::BOLD),
            ));
            header.push(Span::styled("...", theme.fg(FgToken::ToolOutput)));
        }
    }
    if let Some(timeout) = input.args.get("timeout").and_then(Value::as_u64) {
        header.push(Span::styled(
            format!(" (timeout {timeout}s)"),
            theme.fg(FgToken::Muted),
        ));
    }

    let mut lines = vec![Line::from(header)];
    let details = input.render_result.and_then(|r| r.get("details"));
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

    let mut output = extract_result_text(input);
    let footer_marker = full_output_path.or(full_output_error);
    if !is_partial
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

    let trimmed = output.trim();
    if !trimmed.is_empty() {
        lines.push(Line::default());
        // Match legacy/pi bash.ts:55: output uses ToolOutput even on error (ToolErrorBg signals error).
        let out_style = theme.fg(FgToken::ToolOutput);
        let styled_lines: Vec<Line<'static>> = trimmed
            .split('\n')
            .map(|line| Line::from(Span::styled(replace_tabs(line), out_style)))
            .collect();
        if input.expanded {
            for mut line in styled_lines {
                if !pad.is_empty() {
                    line.spans.insert(0, Span::raw(pad.to_string()));
                }
                lines.push(line);
            }
        } else {
            let (kept, hidden) = visual_truncate_tail(
                styled_lines,
                BASH_PREVIEW_LINES,
                input.max_width,
                input.output_pad,
            );
            if hidden > 0 {
                lines.push(earlier_lines_hint(
                    pad,
                    hidden,
                    input.expand_key_hint,
                    theme,
                ));
            }
            lines.extend(kept);
        }
    } else if is_error {
        let error_text = extract_error_text(input);
        if !error_text.is_empty() {
            lines.push(Line::default());
            push_error_block(&mut lines, pad, &error_text, theme);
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
            lines.push(Line::default());
            lines.push(Line::from(vec![
                Span::raw(pad.to_string()),
                Span::styled(
                    format!("[{}]", warnings.join(". ")),
                    theme.fg(FgToken::Warning),
                ),
            ]));
        }
    }

    let recorded_ms = input
        .render_result
        .and_then(|r| r.get("durationMs"))
        .and_then(Value::as_f64)
        .or(input.elapsed_ms);
    if let Some(ms) = recorded_ms {
        let prefix = if is_partial { "Elapsed" } else { "Took" };
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::raw(pad.to_string()),
            Span::styled(
                format!("{prefix} {}", format_tool_duration(ms)),
                theme.fg(FgToken::Muted),
            ),
        ]));
    }

    lines
}

// ============================================================================
// 4. read
// ============================================================================

fn render_read_tool(input: &ToolRenderInput<'_>, pad: &str, is_error: bool) -> Vec<Line<'static>> {
    let theme = input.theme;
    let raw_path = arg_str(input.args, "file_path")
        .or_else(|| arg_str(input.args, "path"))
        .or(input.fallback_detail.map(Ok));
    let path_str = raw_path.as_ref().and_then(|r| r.as_ref().ok()).copied();
    let line_range = format_read_line_range(input.args.get("offset"), input.args.get("limit"));

    let details = input.render_result.and_then(|r| r.get("details"));
    let unsupported_by = details
        .and_then(|d| d.get("imageUnsupportedByModel"))
        .and_then(Value::as_str);

    // Compact classification when collapsed and succeeded (`[skill] name` / `read resource ...`)
    if !input.expanded
        && !is_error
        && unsupported_by.is_none()
        && let Some(path_str) = path_str
        && let Some((kind, label)) = classify_compact_read(path_str, input.cwd)
    {
        let mut spans = vec![Span::raw(pad.to_string())];
        if kind == "skill" {
            spans.push(Span::styled(
                "[skill] ",
                theme
                    .fg(FgToken::CustomMessageLabel)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(label, theme.fg(FgToken::CustomMessageText)));
        } else {
            spans.push(Span::styled(
                format!("read {kind}"),
                theme.fg(FgToken::ToolTitle).add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::raw(" "));
            spans.push(Span::styled(label, theme.fg(FgToken::Accent)));
        }
        if !line_range.is_empty() {
            spans.push(Span::styled(line_range, theme.fg(FgToken::Warning)));
        }
        spans.push(Span::styled(
            format!(" ({} to expand)", input.expand_key_hint),
            theme.fg(FgToken::Dim),
        ));
        return vec![Line::from(spans)];
    }

    let mut header = vec![
        Span::raw(pad.to_string()),
        Span::styled(
            "read",
            theme.fg(FgToken::ToolTitle).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];
    header.extend(render_tool_path_spans(raw_path, input.cwd, None, theme));
    if !line_range.is_empty() {
        header.push(Span::styled(line_range, theme.fg(FgToken::Warning)));
    }
    let mut lines = vec![Line::from(header)];

    if is_error {
        let err = extract_error_text(input);
        if !err.is_empty() {
            lines.push(Line::default());
            push_error_block(&mut lines, pad, &err, theme);
        }
        return lines;
    }

    // Match legacy/pi renderers/read.ts:122-124: collapsed successful `read` shows header only.
    if !input.expanded {
        if let Some(model) = unsupported_by {
            lines.push(Line::from(vec![
                Span::raw(pad.to_string()),
                Span::styled(
                    format!("[{model} does not support images; it saw a placeholder instead]"),
                    theme.fg(FgToken::Warning),
                ),
            ]));
        }
        return lines;
    }

    let output = extract_result_text(input);
    if !output.trim().is_empty() {
        let mut rendered = highlight_source_lines(&output, path_str, pad, theme);
        trim_trailing_blank_lines(&mut rendered, pad);
        if !rendered.is_empty() {
            lines.push(Line::default());
            lines.extend(rendered);
        }
    }

    if let Some(truncation) = details.and_then(|d| d.get("truncation"))
        && truncation
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        let first_line_exceeds = truncation
            .get("firstLineExceedsLimit")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let output_lines = truncation
            .get("outputLines")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let total_lines = truncation
            .get("totalLines")
            .and_then(Value::as_u64)
            .unwrap_or(output_lines);
        let max_lines = truncation
            .get("maxLines")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_MAX_LINES);
        let max_bytes = truncation
            .get("maxBytes")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_MAX_BYTES);
        let warning = if first_line_exceeds {
            format!("[First line exceeds {} limit]", format_size(max_bytes))
        } else if truncation.get("truncatedBy").and_then(Value::as_str) == Some("lines") {
            format!(
                "[Truncated: showing {output_lines} of {total_lines} lines ({max_lines} line limit)]"
            )
        } else {
            format!(
                "[Truncated: {output_lines} lines shown ({} limit)]",
                format_size(max_bytes)
            )
        };
        lines.push(Line::from(vec![
            Span::raw(pad.to_string()),
            Span::styled(warning, theme.fg(FgToken::Warning)),
        ]));
    }

    if let Some(model) = unsupported_by {
        lines.push(Line::from(vec![
            Span::raw(pad.to_string()),
            Span::styled(
                format!("[{model} does not support images; it saw a placeholder instead]"),
                theme.fg(FgToken::Warning),
            ),
        ]));
    }

    lines
}

// ============================================================================
// 5. grep, 6. find, 7. ls
// ============================================================================

fn render_grep_tool(input: &ToolRenderInput<'_>, pad: &str, is_error: bool) -> Vec<Line<'static>> {
    let theme = input.theme;
    let mut header = vec![
        Span::raw(pad.to_string()),
        Span::styled(
            "grep",
            theme.fg(FgToken::ToolTitle).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];
    match arg_str(input.args, "pattern") {
        Some(Err(())) => header.push(Span::styled("[invalid arg]", theme.fg(FgToken::Error))),
        Some(Ok(p)) => header.push(Span::styled(format!("/{p}/"), theme.fg(FgToken::Accent))),
        None => header.push(Span::styled("//", theme.fg(FgToken::Accent))),
    }
    let path_display = match arg_str(input.args, "path") {
        Some(Err(())) => None,
        Some(Ok(p)) if !p.is_empty() => Some(shorten_home_path(p)),
        _ => Some(".".to_string()),
    };
    if let Some(p) = path_display {
        header.push(Span::styled(
            format!(" in {p}"),
            theme.fg(FgToken::ToolOutput),
        ));
    } else {
        header.push(Span::styled(" in ", theme.fg(FgToken::ToolOutput)));
        header.push(Span::styled("[invalid arg]", theme.fg(FgToken::Error)));
    }
    if let Some(Ok(glob)) = arg_str(input.args, "glob")
        && !glob.is_empty()
    {
        header.push(Span::styled(
            format!(" ({glob})"),
            theme.fg(FgToken::ToolOutput),
        ));
    }
    if let Some(limit) = input.args.get("limit").and_then(Value::as_u64) {
        header.push(Span::styled(
            format!(" limit {limit}"),
            theme.fg(FgToken::ToolOutput),
        ));
    }

    let mut lines = vec![Line::from(header)];
    push_preview_or_error(&mut lines, input, pad, GREP_PREVIEW_LINES, is_error, theme);

    if let Some(details) = input.render_result.and_then(|r| r.get("details")) {
        let mut warnings = Vec::new();
        if let Some(limit) = details.get("matchLimitReached").and_then(Value::as_u64) {
            warnings.push(format!("{limit} matches limit"));
        }
        if let Some(trunc) = details.get("truncation")
            && trunc
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            let max_b = trunc
                .get("maxBytes")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_MAX_BYTES);
            warnings.push(format!("{} limit", format_size(max_b)));
        }
        if details
            .get("linesTruncated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            warnings.push("some lines truncated".to_string());
        }
        if !warnings.is_empty() {
            lines.push(Line::from(vec![
                Span::raw(pad.to_string()),
                Span::styled(
                    format!("[Truncated: {}]", warnings.join(", ")),
                    theme.fg(FgToken::Warning),
                ),
            ]));
        }
    }

    lines
}

fn render_find_tool(input: &ToolRenderInput<'_>, pad: &str, is_error: bool) -> Vec<Line<'static>> {
    let theme = input.theme;
    let mut header = vec![
        Span::raw(pad.to_string()),
        Span::styled(
            "find",
            theme.fg(FgToken::ToolTitle).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];
    match arg_str(input.args, "pattern") {
        Some(Err(())) => header.push(Span::styled("[invalid arg]", theme.fg(FgToken::Error))),
        Some(Ok(p)) => header.push(Span::styled(p.to_string(), theme.fg(FgToken::Accent))),
        None => {}
    }
    let path_display = match arg_str(input.args, "path") {
        Some(Err(())) => None,
        Some(Ok(p)) if !p.is_empty() => Some(shorten_home_path(p)),
        _ => Some(".".to_string()),
    };
    if let Some(p) = path_display {
        header.push(Span::styled(
            format!(" in {p}"),
            theme.fg(FgToken::ToolOutput),
        ));
    } else {
        header.push(Span::styled(" in ", theme.fg(FgToken::ToolOutput)));
        header.push(Span::styled("[invalid arg]", theme.fg(FgToken::Error)));
    }
    if let Some(limit) = input.args.get("limit").and_then(Value::as_u64) {
        header.push(Span::styled(
            format!(" (limit {limit})"),
            theme.fg(FgToken::ToolOutput),
        ));
    }

    let mut lines = vec![Line::from(header)];
    push_preview_or_error(&mut lines, input, pad, FIND_PREVIEW_LINES, is_error, theme);

    if let Some(details) = input.render_result.and_then(|r| r.get("details")) {
        let mut warnings = Vec::new();
        if let Some(limit) = details.get("resultLimitReached").and_then(Value::as_u64) {
            warnings.push(format!("{limit} results limit"));
        }
        if let Some(trunc) = details.get("truncation")
            && trunc
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            let max_b = trunc
                .get("maxBytes")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_MAX_BYTES);
            warnings.push(format!("{} limit", format_size(max_b)));
        }
        if !warnings.is_empty() {
            lines.push(Line::from(vec![
                Span::raw(pad.to_string()),
                Span::styled(
                    format!("[Truncated: {}]", warnings.join(", ")),
                    theme.fg(FgToken::Warning),
                ),
            ]));
        }
    }

    lines
}

fn render_ls_tool(input: &ToolRenderInput<'_>, pad: &str, is_error: bool) -> Vec<Line<'static>> {
    let theme = input.theme;
    let raw_path = arg_str(input.args, "path").or(input.fallback_detail.map(Ok));
    let mut header = vec![
        Span::raw(pad.to_string()),
        Span::styled(
            "ls",
            theme.fg(FgToken::ToolTitle).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];
    header.extend(render_tool_path_spans(
        raw_path,
        input.cwd,
        Some("."),
        theme,
    ));
    if let Some(limit) = input.args.get("limit").and_then(Value::as_u64) {
        header.push(Span::styled(
            format!(" (limit {limit})"),
            theme.fg(FgToken::ToolOutput),
        ));
    }

    let mut lines = vec![Line::from(header)];
    push_preview_or_error(&mut lines, input, pad, LS_PREVIEW_LINES, is_error, theme);

    if let Some(details) = input.render_result.and_then(|r| r.get("details")) {
        let mut warnings = Vec::new();
        if let Some(limit) = details.get("entryLimitReached").and_then(Value::as_u64) {
            warnings.push(format!("{limit} entries limit"));
        }
        if let Some(trunc) = details.get("truncation")
            && trunc
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            let max_b = trunc
                .get("maxBytes")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_MAX_BYTES);
            warnings.push(format!("{} limit", format_size(max_b)));
        }
        if !warnings.is_empty() {
            lines.push(Line::from(vec![
                Span::raw(pad.to_string()),
                Span::styled(
                    format!("[Truncated: {}]", warnings.join(", ")),
                    theme.fg(FgToken::Warning),
                ),
            ]));
        }
    }

    lines
}

// ============================================================================
// 8. Generic Fallback (MCP / custom non-extension-rendered tools)
// ============================================================================

fn render_fallback_tool(
    input: &ToolRenderInput<'_>,
    pad: &str,
    is_error: bool,
) -> Vec<Line<'static>> {
    let theme = input.theme;
    let mut lines = format_tool_call_with_args(input.name, input.args, input.expanded, pad, theme);
    push_preview_or_error(
        &mut lines,
        input,
        pad,
        FALLBACK_PREVIEW_LINES,
        is_error,
        theme,
    );
    lines
}

fn format_tool_call_with_args(
    title: &str,
    args: &Value,
    expanded: bool,
    pad: &str,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let title_span = Span::styled(
        title.to_string(),
        theme.fg(FgToken::ToolTitle).add_modifier(Modifier::BOLD),
    );
    let Some(obj) = args.as_object() else {
        return vec![Line::from(vec![Span::raw(pad.to_string()), title_span])];
    };
    if obj.is_empty() {
        return vec![Line::from(vec![Span::raw(pad.to_string()), title_span])];
    }
    if expanded {
        let mut lines = vec![Line::from(vec![Span::raw(pad.to_string()), title_span])];
        for (key, value) in obj {
            let text = match value.as_str() {
                Some(s) => s.to_string(),
                None => serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()),
            };
            let normalized = replace_tabs(&normalize_display_text(&text));
            for (idx, row) in normalized.split('\n').enumerate() {
                let formatted = if idx == 0 {
                    format!("  {key}: {row}")
                } else {
                    format!("    {row}")
                };
                lines.push(Line::from(vec![
                    Span::raw(pad.to_string()),
                    Span::styled(formatted, theme.fg(FgToken::Muted)),
                ]));
            }
        }
        return lines;
    }

    let pairs = obj
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(" ");
    let preview = if pairs.chars().count() > COLLAPSED_ARGS_CHARS {
        let prefix: String = pairs.chars().take(COLLAPSED_ARGS_CHARS - 3).collect();
        format!("{prefix}...")
    } else {
        pairs
    };
    vec![Line::from(vec![
        Span::raw(pad.to_string()),
        title_span,
        Span::raw(" "),
        Span::styled(preview, theme.fg(FgToken::Muted)),
    ])]
}

// ============================================================================
// Shared Helpers
// ============================================================================

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<Result<&'a str, ()>> {
    let val = args.get(key)?;
    if val.is_null() {
        return Some(Ok(""));
    }
    match val.as_str() {
        Some(s) => Some(Ok(s)),
        None => Some(Err(())),
    }
}

fn normalize_display_text(text: &str) -> String {
    text.replace('\r', "")
}

fn shorten_home_path(raw: &str) -> String {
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

fn render_tool_path_spans(
    raw: Option<Result<&str, ()>>,
    cwd: &str,
    empty_fallback: Option<&str>,
    theme: &Theme,
) -> Vec<Span<'static>> {
    match raw {
        Some(Err(())) => vec![Span::styled("[invalid arg]", theme.fg(FgToken::Error))],
        Some(Ok(s)) if !s.is_empty() => {
            let display = format_path_relative_or_short(s, cwd);
            vec![Span::styled(display, theme.fg(FgToken::Accent))]
        }
        _ => {
            if let Some(fallback) = empty_fallback {
                vec![Span::styled(
                    fallback.to_string(),
                    theme.fg(FgToken::Accent),
                )]
            } else {
                vec![Span::styled("...", theme.fg(FgToken::ToolOutput))]
            }
        }
    }
}

fn format_path_relative_or_short(raw: &str, cwd: &str) -> String {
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

fn classify_compact_read(raw_path: &str, cwd: &str) -> Option<(&'static str, String)> {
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

pub(crate) fn format_read_line_range(offset: Option<&Value>, limit: Option<&Value>) -> String {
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

fn extract_result_text(input: &ToolRenderInput<'_>) -> String {
    if let Some(res) = input.render_result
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
    input
        .fallback_output
        .map(normalize_display_text)
        .unwrap_or_default()
}

fn extract_error_text(input: &ToolRenderInput<'_>) -> String {
    let from_result = extract_result_text(input);
    if !from_result.trim().is_empty() {
        return from_result.trim().to_string();
    }
    if let ToolState::Failed(err) = input.state {
        return err.trim().to_string();
    }
    String::new()
}

fn push_error_block(lines: &mut Vec<Line<'static>>, pad: &str, text: &str, theme: &Theme) {
    for line in normalize_display_text(text).split('\n') {
        lines.push(Line::from(vec![
            Span::raw(pad.to_string()),
            Span::styled(replace_tabs(line), theme.fg(FgToken::Error)),
        ]));
    }
}

fn push_preview_or_error(
    lines: &mut Vec<Line<'static>>,
    input: &ToolRenderInput<'_>,
    pad: &str,
    preview_limit: usize,
    is_error: bool,
    theme: &Theme,
) {
    if is_error {
        let err = extract_error_text(input);
        if !err.is_empty() {
            lines.push(Line::default());
            push_error_block(lines, pad, &err, theme);
        }
        return;
    }
    let output = extract_result_text(input);
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return;
    }
    let raw_lines = trimmed.split('\n').collect::<Vec<_>>();
    let max_lines = if input.expanded {
        raw_lines.len()
    } else {
        preview_limit
    };
    lines.push(Line::default());
    for line in raw_lines.iter().take(max_lines) {
        lines.push(Line::from(vec![
            Span::raw(pad.to_string()),
            Span::styled(replace_tabs(line), theme.fg(FgToken::ToolOutput)),
        ]));
    }
    if raw_lines.len() > max_lines {
        lines.push(more_lines_hint(
            pad,
            raw_lines.len() - max_lines,
            input.expand_key_hint,
            theme,
        ));
    }
}

fn earlier_lines_hint(
    pad: &str,
    hidden: usize,
    expand_key_hint: &str,
    theme: &Theme,
) -> Line<'static> {
    Line::from(vec![
        Span::raw(pad.to_string()),
        Span::styled(
            format!("... ({hidden} earlier lines, "),
            theme.fg(FgToken::Muted),
        ),
        Span::styled(expand_key_hint.to_string(), theme.fg(FgToken::Dim)),
        Span::styled(" to expand)", theme.fg(FgToken::Muted)),
    ])
}

fn more_lines_hint(
    pad: &str,
    remaining: usize,
    expand_key_hint: &str,
    theme: &Theme,
) -> Line<'static> {
    Line::from(vec![
        Span::raw(pad.to_string()),
        Span::styled(
            format!("... ({remaining} more lines, "),
            theme.fg(FgToken::Muted),
        ),
        Span::styled(expand_key_hint.to_string(), theme.fg(FgToken::Dim)),
        Span::styled(" to expand)", theme.fg(FgToken::Muted)),
    ])
}

fn more_lines_with_total_hint(
    pad: &str,
    remaining: usize,
    total: usize,
    expand_key_hint: &str,
    theme: &Theme,
) -> Line<'static> {
    Line::from(vec![
        Span::raw(pad.to_string()),
        Span::styled(
            format!("... ({remaining} more lines, {total} total, "),
            theme.fg(FgToken::Muted),
        ),
        Span::styled(expand_key_hint.to_string(), theme.fg(FgToken::Dim)),
        Span::styled(" to expand)", theme.fg(FgToken::Muted)),
    ])
}

fn format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{}KB", bytes / 1024)
    } else {
        format!("{bytes}B")
    }
}

pub(crate) fn format_tool_duration(ms: f64) -> String {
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

fn lang_from_path(raw_path: &str) -> Option<highlight::Lang> {
    let path = Path::new(raw_path);
    if let Some(ext) = path.extension().and_then(|e| e.to_str())
        && let Some(lang) = highlight::lang_for_tag(ext)
    {
        return Some(lang);
    }
    let name = path.file_name()?.to_str()?;
    highlight::lang_for_tag(name)
}

fn token_style(class: TokenClass, theme: &Theme) -> Style {
    match class {
        TokenClass::Keyword => theme.fg(FgToken::SyntaxKeyword),
        TokenClass::Literal | TokenClass::Number => theme.fg(FgToken::SyntaxNumber),
        TokenClass::String => theme.fg(FgToken::SyntaxString),
        TokenClass::Comment => theme.fg(FgToken::SyntaxComment),
        TokenClass::Type => theme.fg(FgToken::SyntaxType),
        TokenClass::Function => theme.fg(FgToken::SyntaxFunction),
        TokenClass::Meta => theme.fg(FgToken::SyntaxVariable),
        TokenClass::Added => theme.fg(FgToken::ToolDiffAdded),
        TokenClass::Removed => theme.fg(FgToken::ToolDiffRemoved),
    }
}

fn highlight_source_lines(
    source: &str,
    path: Option<&str>,
    pad: &str,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let normalized = replace_tabs(&normalize_display_text(source));
    let raw_lines = normalized.split('\n').collect::<Vec<_>>();
    let default_style = theme.fg(FgToken::ToolOutput);
    let Some(lang) = path.and_then(lang_from_path) else {
        return raw_lines
            .into_iter()
            .map(|line| {
                Line::from(vec![
                    Span::raw(pad.to_string()),
                    Span::styled(line.to_string(), default_style),
                ])
            })
            .collect();
    };

    let token_rows = highlight::tokenize(lang, &normalized);
    raw_lines
        .into_iter()
        .enumerate()
        .map(|(idx, line)| {
            let mut spans = vec![Span::raw(pad.to_string())];
            let tokens = token_rows.get(idx).map_or(&[][..], Vec::as_slice);
            let mut cursor = 0usize;
            for token in tokens {
                if token.range.start > cursor && token.range.start <= line.len() {
                    spans.push(Span::styled(
                        line[cursor..token.range.start].to_string(),
                        theme.fg(FgToken::Text),
                    ));
                }
                if token.range.end <= line.len() && token.range.start < token.range.end {
                    spans.push(Span::styled(
                        line[token.range.clone()].to_string(),
                        token_style(token.class, theme),
                    ));
                    cursor = token.range.end;
                }
            }
            if cursor < line.len() {
                spans.push(Span::styled(
                    line[cursor..].to_string(),
                    theme.fg(FgToken::Text),
                ));
            }
            Line::from(spans)
        })
        .collect()
}

fn trim_trailing_blank_lines(lines: &mut Vec<Line<'static>>, pad: &str) {
    while let Some(last) = lines.last() {
        let is_empty = last
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<String>()
            == pad;
        if is_empty {
            lines.pop();
        } else {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn edit_renderer_shows_diff_by_default_even_when_collapsed() {
        let theme = Theme::builtin_dark();
        let args = json!({ "path": "src/main.rs", "edits": [{ "oldText": "a", "newText": "b" }] });
        let result = json!({
            "content": [{ "type": "text", "text": "Successfully replaced 1 block(s)" }],
            "details": { "diff": "-1 a\n+1 b", "firstChangedLine": 1 }
        });
        let card = render_tool_card(ToolRenderInput {
            name: "edit",
            args: &args,
            fallback_detail: None,
            fallback_output: None,
            render_result: Some(&result),
            edit_preview: None,
            state: &ToolState::Succeeded,
            expanded: false,
            expand_key_hint: "ctrl+o",
            cwd: "/workspace",
            output_pad: 1,
            max_width: None,
            elapsed_ms: None,
            theme: &theme,
        });
        let text = card
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("edit src/main.rs"));
        assert!(text.contains("-1 a"));
        assert!(text.contains("+1 b"));
        assert_eq!(card.background, theme.bg_color(BgToken::ToolSuccessBg));
    }

    #[test]
    fn write_and_bash_renderers_truncate_when_collapsed_and_expand_cleanly() {
        let theme = Theme::builtin_dark();
        let content = (1..=14)
            .map(|i| format!("let x_{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        let args = json!({ "path": "lib.rs", "content": content });
        let collapsed = render_tool_card(ToolRenderInput {
            name: "write",
            args: &args,
            fallback_detail: None,
            fallback_output: None,
            render_result: None,
            edit_preview: None,
            state: &ToolState::Succeeded,
            expanded: false,
            expand_key_hint: "ctrl+o",
            cwd: "/workspace",
            output_pad: 1,
            max_width: None,
            elapsed_ms: None,
            theme: &theme,
        });
        let collapsed_text = collapsed
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(collapsed_text.contains("let x_10 = 10;"));
        assert!(!collapsed_text.contains("let x_14 = 14;"));
        assert!(collapsed_text.contains("4 more lines, 14 total"));

        let bash_args = json!({ "command": "cargo test" });
        let bash_out = (1..=8)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let bash_res =
            json!({ "content": [{ "type": "text", "text": bash_out }], "durationMs": 1400.0 });
        let bash_card = render_tool_card(ToolRenderInput {
            name: "bash",
            args: &bash_args,
            fallback_detail: None,
            fallback_output: None,
            render_result: Some(&bash_res),
            edit_preview: None,
            state: &ToolState::Succeeded,
            expanded: false,
            expand_key_hint: "ctrl+o",
            cwd: "/workspace",
            output_pad: 1,
            max_width: None,
            elapsed_ms: None,
            theme: &theme,
        });
        let bash_text = bash_card
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(bash_text.contains("$ cargo test"));
        assert!(bash_text.contains("3 earlier lines"));
        assert!(bash_text.contains("line 8"));
        assert!(!bash_text.contains("line 1\n"));
        assert!(bash_text.contains("Took 1.4s"));
    }

    #[test]
    fn read_renderer_classifies_skill_compactly_when_collapsed() {
        let theme = Theme::builtin_dark();
        let args = json!({ "path": "/workspace/.pi/skills/demo-skill/SKILL.md" });
        let res = json!({ "content": [{ "type": "text", "text": "# Demo Skill" }] });
        let card = render_tool_card(ToolRenderInput {
            name: "read",
            args: &args,
            fallback_detail: None,
            fallback_output: None,
            render_result: Some(&res),
            edit_preview: None,
            state: &ToolState::Succeeded,
            expanded: false,
            expand_key_hint: "ctrl+o",
            cwd: "/workspace",
            output_pad: 1,
            max_width: None,
            elapsed_ms: None,
            theme: &theme,
        });
        let text = card
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("[skill] demo-skill"));
        assert!(text.contains("(ctrl+o to expand)"));
    }
}
