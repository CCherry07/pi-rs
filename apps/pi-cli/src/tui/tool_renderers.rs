//! Generic fallback presentation for tools without a registered [`pi_plugin::ToolPresenter`]
//! (such as arbitrary MCP or custom tools) and `!`/`!!` interactive shell cards.
//!
//! Built-in coding tools (`read`, `write`, `edit`, `hashline_edit`, `bash`, `powershell`,
//! `grep`, `find`, `ls`) and feature tools (such as subagents) own their own [`ToolPresenter`]
//! implementations inside their respective plugin crates and render through [`super::presentation`].

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::diff::replace_tabs;
use super::theme::{BgToken, FgToken, Theme};
use super::{ShellState, ToolState};

const SHELL_CARD_PREVIEW_LINES: usize = 20;
const FALLBACK_PREVIEW_LINES: usize = 10;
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
    pub(crate) fallback_output: Option<&'a str>,
    pub(crate) render_result: Option<&'a Value>,
    pub(crate) state: &'a ToolState,
    pub(crate) expanded: bool,
    pub(crate) expand_key_hint: &'a str,
    pub(crate) output_pad: usize,
    pub(crate) max_width: Option<u16>,
    pub(crate) theme: &'a Theme,
}

#[cfg(test)]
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
    let bg_token = if is_partial {
        BgToken::ToolPendingBg
    } else if is_error {
        BgToken::ToolErrorBg
    } else {
        BgToken::ToolSuccessBg
    };

    let mut body = render_fallback_tool(&input, &pad, is_error);
    if let Some(max_width) = input.max_width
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

fn normalize_display_text(text: &str) -> String {
    text.replace('\r', "")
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fallback_tool_card_truncates_output_and_expands_arguments() {
        let theme = Theme::builtin_dark();
        let args = json!({ "query": "status", "limit": 5 });
        let output = (1..=14)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let collapsed = render_tool_card(ToolRenderInput {
            name: "mcp_search",
            args: &args,
            fallback_output: Some(&output),
            render_result: None,
            state: &ToolState::Succeeded,
            expanded: false,
            expand_key_hint: "ctrl+o",
            output_pad: 1,
            max_width: Some(80),
            theme: &theme,
        });
        let text = collapsed
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("mcp_search"));
        assert!(text.contains("row 10"));
        assert!(!text.contains("row 14"));
        assert!(text.contains("4 more lines"));
        assert_eq!(collapsed.background, theme.bg_color(BgToken::ToolSuccessBg));
    }
}
