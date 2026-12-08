//! Direct Ratatui tool, custom-message, user-message, shell, summary, skill, and error renderers
//! for [`crate::TidyPlugin`] (`features = ["ratatui"]`).
//!
//! Replaces the old TUI-chrome-only `Presentation` IR variants (`Framed`, `Ruled`, `Latex`,
//! `Rule`, `Collapsible`) with direct `ratatui_core::text::{Line, Span}` rendering and typed
//! [`TuiSpot`] hit-targets.

use std::sync::Arc;
use std::time::Instant;

use pi_plugin::PresentationIconSet;
use pi_plugin::ratatui::style::{Modifier, Style};
use pi_plugin::ratatui::text::{Line, Span};
use pi_plugin::ratatui::{
    AttachmentTransform, DiffRenderRequest, MarkdownOpts, MessageWidgetRenderer, NextMessageWidget,
    NextToolWidget, RenderedView, ThemeToken, ToolWidgetRenderer, TranscriptEntry,
    TranscriptEntryKind, TranscriptShellState, TranscriptToolState, TuiHost, TuiHoverBand,
    TuiLayoutEnv, TuiSpot, TuiTheme,
};
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

use crate::bash_highlight::{
    COLLAPSED_COMMAND_CHARS, collapse_bash_command, highlight_bash_lines, highlight_bash_spans,
};
use crate::colors::{
    MessageColorKind, format_message_time, message_border_color, tool_border_color,
    tool_identity_color,
};
use crate::config::TidyConfig;
use crate::diff_context::trim_diff_context;
use crate::extension_notice::{notice_body_text, notice_label};
use crate::icons::{
    MESSAGE_ICON_USER, MessageIconKind, chip_labels, file_icon, is_path_arg_tool, message_icon,
    shorten_display_path, shorten_path, tool_kind_icon,
};
use crate::nested_calls::{NestedCall, NestedRun, NestedStatus, nested_run_of};
use crate::presenter::{is_latex_path, is_markdown_path};

use super::chrome::{
    ACTION_NESTED_FOLD_ROW, ACTION_SKILL_TOGGLE, TidyFrameOptions, clip_spans_to_width,
    hover_band_line, hovered_copy_chip_id, hug_content_width, is_spot_hovered, make_spot,
    message_header_spans, render_tidy_frame_lines, spans_width, trim_blank_line_edges,
    trim_blank_line_edges_with_offset, wrap_plain_lines,
};
use super::state::TidyUiState;

/// Direct Ratatui [`ToolWidgetRenderer`] wrapping built-in, MCP, nested-call, and third-party
/// tools in transparent horizontal-rule (`rail`) or rounded (`frame`) tidy surfaces.
pub(crate) struct TidyToolWidgetRenderer {
    ui_state: Arc<TidyUiState>,
}

impl TidyToolWidgetRenderer {
    pub(crate) fn new(ui_state: Arc<TidyUiState>) -> Self {
        Self { ui_state }
    }
}

impl ToolWidgetRenderer for TidyToolWidgetRenderer {
    fn revision(&self) -> u64 {
        self.ui_state.revision()
    }

    fn matches(&self, _tool_name: &str) -> bool {
        true
    }

    fn render_tool(
        &self,
        entry: &TranscriptEntry,
        width: usize,
        expanded: bool,
        unframed: bool,
        env: &TuiLayoutEnv<'_>,
        host: &dyn TuiHost,
        next: NextToolWidget<'_>,
    ) -> Option<RenderedView> {
        let cfg = self.ui_state.config();
        if !cfg.enabled {
            return next(entry, width, expanded, unframed, env, host);
        }
        let TranscriptEntryKind::Tool {
            name,
            detail,
            input,
            output,
            render_result,
            state,
            started_elapsed_ms,
            preview_diff,
            ..
        } = &entry.kind
        else {
            return next(entry, width, expanded, unframed, env, host);
        };

        let theme = host.theme();
        let ascii = env.icon_set == PresentationIconSet::Ascii || theme.ascii_only();
        let icons = cfg.icons && !ascii;
        let pad = if unframed { 0 } else { env.pad };
        let available = width.saturating_sub(pad.saturating_mul(2)).max(6);
        let content_w = if unframed {
            width.max(4)
        } else {
            available.saturating_sub(4).max(4)
        };

        let parsed_args = input
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        let is_partial = matches!(
            state,
            TranscriptToolState::Pending | TranscriptToolState::Running
        );
        let is_error = matches!(state, TranscriptToolState::Failed(_))
            || render_result
                .as_ref()
                .and_then(|r| r.get("isError"))
                .and_then(Value::as_bool)
                == Some(true);
        let error_message = match state {
            TranscriptToolState::Failed(msg) => Some(msg.as_str()),
            _ => None,
        };
        let duration_ms = render_result
            .as_ref()
            .and_then(|r| r.get("durationMs"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .or_else(|| started_elapsed_ms.map(|ms| ms as f64));
        let result_text = extract_result_text(output.as_deref(), render_result.as_ref());

        // 1. Nested program tools (`codemode`, `fabric_exec`, etc.)
        if let Some(run) = nested_run_of(render_result.as_ref())
            && (!run.calls.is_empty() || run.omitted > 0)
        {
            return Some(self.render_nested_tool_view(
                entry.index,
                name,
                &parsed_args,
                &run,
                &result_text,
                is_partial,
                is_error,
                duration_ms,
                &cfg,
                unframed,
                pad,
                available,
                content_w,
                icons,
                ascii,
                env,
                host,
            ));
        }

        // 2. Compute tidy-enhanced body lines & attachments.
        let mut body_view = match name.as_str() {
            "bash" | "powershell" => render_tidy_bash_body(
                name,
                &parsed_args,
                &result_text,
                is_error,
                error_message,
                expanded,
                &cfg,
                content_w,
                ascii,
                env,
                theme,
            ),
            "edit" | "hashline_edit" => render_tidy_edit_body(
                name,
                &parsed_args,
                render_result.as_ref(),
                preview_diff.as_deref(),
                &result_text,
                is_error,
                error_message,
                expanded,
                &cfg,
                content_w,
                env,
                host,
            )
            .unwrap_or_else(|| {
                next(entry, content_w, expanded, true, env, host).unwrap_or_default()
            }),
            "write" => render_tidy_write_body(
                &parsed_args,
                detail.as_deref(),
                &result_text,
                is_error,
                error_message,
                expanded,
                &cfg,
                content_w,
                env,
                host,
            )
            .unwrap_or_else(|| {
                next(entry, content_w, expanded, true, env, host).unwrap_or_default()
            }),
            "read" => render_tidy_read_body(
                &parsed_args,
                detail.as_deref(),
                &result_text,
                is_error,
                expanded,
                &cfg,
                content_w,
                env,
                host,
            )
            .unwrap_or_else(|| {
                next(entry, content_w, expanded, true, env, host).unwrap_or_default()
            }),
            _ => next(entry, content_w, expanded, true, env, host).unwrap_or_else(|| {
                fallback_tool_body(
                    name,
                    &parsed_args,
                    detail.as_deref(),
                    &result_text,
                    is_error,
                    error_message,
                    expanded,
                    content_w,
                    theme,
                )
            }),
        };

        let (trimmed_lines, leading_blank) = trim_blank_line_edges_with_offset(body_view.lines);
        let body_len = trimmed_lines.len();
        body_view.lines = trimmed_lines;
        if leading_blank > 0 {
            for spot in &mut body_view.spots {
                spot.line = spot.line.saturating_sub(leading_blank);
            }
        }
        if body_view.lines.is_empty() {
            body_view.lines.push(Line::default());
        }

        if unframed {
            body_view.host_attachments = host.transform_attachments(
                body_view.host_attachments,
                AttachmentTransform {
                    skip_rows: leading_blank,
                    max_rows: Some(body_len),
                    ..AttachmentTransform::default()
                },
            );
            return Some(body_view);
        }

        let border_color = tool_border_color(&cfg, name, is_partial, is_error);
        let border_style = theme
            .resolve_style_color(&border_color)
            .map(|c| Style::default().fg(c))
            .unwrap_or_else(|| theme.fg(ThemeToken::Border));
        let (title_spans, copy_text) = build_tool_title_spans(
            name,
            &parsed_args,
            is_partial,
            duration_ms,
            &cfg,
            border_style,
            icons,
            ascii,
            env.cwd,
            theme,
        );
        let chip_id = format!("tool:{}", entry.index);
        let copied_id = self
            .ui_state
            .active_copied_chip(Instant::now())
            .map(|(id, _)| id);
        let chip_hovered =
            hovered_copy_chip_id(env.hovered_spot.as_ref()).as_deref() == Some(chip_id.as_str());
        let chip_copied = copied_id.as_deref() == Some(chip_id.as_str());

        let mut opts = TidyFrameOptions::new(cfg.style, available, pad, border_style);
        opts.title_spans = title_spans;
        opts.copy_chip = copy_text.map(|payload| (chip_id, payload));
        opts.icons = icons;
        opts.ascii = ascii;
        opts.chip_hovered = chip_hovered;
        opts.chip_copied = chip_copied;

        let (lines, mut spots) = render_tidy_frame_lines(body_view.lines, &opts, theme);
        let col_shift = pad + 2;
        for mut spot in body_view.spots {
            spot.line += 1;
            spot.col_start += col_shift;
            spot.col_end += col_shift;
            spots.push(spot);
        }
        let host_attachments = host.transform_attachments(
            body_view.host_attachments,
            opts.attachment_transform(leading_blank, Some(body_len)),
        );
        Some(RenderedView {
            lines,
            spots,
            background_spans: Vec::new(),
            host_attachments,
        })
    }
}

impl TidyToolWidgetRenderer {
    #[allow(clippy::too_many_arguments)]
    fn render_nested_tool_view(
        &self,
        transcript_index: usize,
        tool_name: &str,
        args: &Value,
        run: &NestedRun,
        result_text: &str,
        is_partial: bool,
        is_error: bool,
        duration_ms: Option<f64>,
        cfg: &TidyConfig,
        unframed: bool,
        pad: usize,
        available: usize,
        content_w: usize,
        icons: bool,
        ascii: bool,
        env: &TuiLayoutEnv<'_>,
        host: &dyn TuiHost,
    ) -> RenderedView {
        let theme = host.theme();
        let border_color = tool_border_color(cfg, tool_name, is_partial, is_error);
        let border_style = theme
            .resolve_style_color(&border_color)
            .map(|c| Style::default().fg(c))
            .unwrap_or_else(|| theme.fg(ThemeToken::Border));
        let rule_ch = if ascii { "-" } else { "─" };
        let rule_style = theme.fg(ThemeToken::BorderMuted);

        let mut body_lines: Vec<Line<'static>> = Vec::new();
        let mut body_spots: Vec<TuiSpot> = Vec::new();

        // 1. Collapsible `script` section
        let script_source = args
            .get("code")
            .or_else(|| args.get("script"))
            .and_then(Value::as_str)
            .map(|s| s.trim_end())
            .filter(|s| !s.is_empty());
        if let Some(code) = script_source {
            let line_count = code.lines().count().max(1);
            let open = self.ui_state.section_is_open(transcript_index, "script");
            let payload = format!("{transcript_index}\nscript");
            let hovered =
                is_spot_hovered(env.hovered_spot.as_ref(), ACTION_NESTED_FOLD_ROW, &payload);
            let arrow = fold_arrow(open, hovered, ascii);
            let row_idx = body_lines.len();
            let line = Line::from(vec![
                Span::styled(format!("{arrow} "), theme.fg(ThemeToken::Accent)),
                Span::styled("script", theme.fg(ThemeToken::Muted)),
                Span::styled(
                    format!(
                        " {} {}",
                        if ascii { "|" } else { "·" },
                        plural(line_count, "line")
                    ),
                    theme.fg(ThemeToken::Dim),
                ),
            ]);
            body_lines.push(if hovered {
                hover_band_line(line, content_w, theme)
            } else {
                line
            });
            body_spots.push(make_spot(
                row_idx,
                0,
                content_w.max(1),
                ACTION_NESTED_FOLD_ROW,
                payload,
                TuiHoverBand::FullLine,
            ));
            if open {
                for mut code_line in host.highlight_code("javascript", code) {
                    code_line.spans.insert(0, Span::raw("  "));
                    body_lines.push(code_line);
                }
            }
            body_lines.push(Line::from(Span::styled(
                rule_ch.repeat(content_w),
                rule_style,
            )));
        }

        // 2. Aligned nested call rows + errors + diffs + truncated output
        let name_width = run
            .calls
            .iter()
            .map(|c| c.name.len())
            .max()
            .unwrap_or(0)
            .min(14);
        let output_keep = cfg.bash_result_lines.max(1);
        for call in &run.calls {
            let (glyph, glyph_token) = match call.status {
                NestedStatus::Running => (if ascii { "..." } else { "…" }, ThemeToken::Warning),
                NestedStatus::Error => (if ascii { "x" } else { "✗" }, ThemeToken::Error),
                NestedStatus::Cancelled => (if ascii { "-" } else { "⊘" }, ThemeToken::Muted),
                NestedStatus::Ok => (if ascii { "+" } else { "✓" }, ThemeToken::Success),
            };
            let tool_color = tool_identity_color(cfg, &call.name);
            let tool_style = theme
                .resolve_style_color(&tool_color)
                .map(|c| Style::default().fg(c))
                .unwrap_or_else(|| theme.fg(ThemeToken::Accent));
            let name_pad = " ".repeat(name_width.saturating_sub(call.name.len()));
            let mut row = vec![Span::styled(format!("{glyph} "), theme.fg(glyph_token))];
            if icons {
                row.push(Span::styled(
                    format!("{} {}{name_pad}", tool_kind_icon(&call.name), call.name),
                    tool_style,
                ));
            } else {
                row.push(Span::styled(format!("{}{name_pad}", call.name), tool_style));
            }
            let args_str = summarize_nested_args(call);
            if !args_str.is_empty() {
                row.push(Span::raw(" "));
                row.push(Span::styled(args_str, theme.fg(ThemeToken::Muted)));
            }
            if let Some(dur) = format_nested_duration(call.duration_ms) {
                row.push(Span::raw("  "));
                row.push(Span::styled(dur, theme.fg(ThemeToken::Dim)));
            }
            if let Some(cost) = call.cost {
                row.push(Span::styled(
                    format!("  ${cost:.4}"),
                    theme.fg(ThemeToken::Dim),
                ));
            }
            body_lines.push(Line::from(clip_spans_to_width(row, content_w, ascii)));

            if call.status.failed()
                && let Some(err) = &call.error
            {
                for line in err.lines() {
                    body_lines.push(Line::from(vec![
                        Span::raw("    "),
                        Span::styled(line.to_string(), theme.fg(ThemeToken::Error)),
                    ]));
                }
            }
            if let Some(diff) = &call.diff {
                let trimmed = trim_diff_context(diff, cfg.diff_context);
                let file_path = call
                    .args
                    .as_ref()
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("path").or_else(|| o.get("file_path")))
                    .and_then(Value::as_str);
                if let Some(diff_lines) = host.render_diff(DiffRenderRequest {
                    diff: &trimmed,
                    file_path,
                    width: content_w,
                    split: cfg.split_diff,
                    split_min_width: cfg.split_diff_min_width,
                    max_lines: Some(cfg.diff_lines.max(1)),
                    context_lines: Some(cfg.diff_context),
                    show_expand_hint: false,
                }) {
                    body_lines.extend(diff_lines);
                }
            }
            if call.status != NestedStatus::Error
                && !matches!(call.name.as_str(), "edit" | "hashline_edit" | "write")
                && let Some(out) = &call.output
            {
                let lines: Vec<&str> = out.trim_end().split('\n').collect();
                for line in lines.iter().take(output_keep) {
                    body_lines.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled((*line).to_string(), theme.fg(ThemeToken::ToolOutput)),
                    ]));
                }
                if lines.len() > output_keep {
                    body_lines.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(
                            format!(
                                "{} {}",
                                if ascii { "..." } else { "…" },
                                plural(lines.len() - output_keep, "more line")
                            ),
                            theme.fg(ThemeToken::Dim),
                        ),
                    ]));
                }
            }
        }

        if run.omitted > 0 {
            body_lines.push(Line::from(Span::styled(
                format!(
                    "  {} {} omitted",
                    if ascii { "..." } else { "…" },
                    plural(run.omitted, "call")
                ),
                theme.fg(ThemeToken::Dim),
            )));
        }

        // 3. Collapsible `output` section
        let trimmed_result = result_text.trim();
        if !trimmed_result.is_empty() {
            let out_lines = trimmed_result.lines().count().max(1);
            body_lines.push(Line::from(Span::styled(
                rule_ch.repeat(content_w),
                rule_style,
            )));
            let open = self.ui_state.section_is_open(transcript_index, "output");
            let payload = format!("{transcript_index}\noutput");
            let hovered =
                is_spot_hovered(env.hovered_spot.as_ref(), ACTION_NESTED_FOLD_ROW, &payload);
            let arrow = fold_arrow(open, hovered, ascii);
            let row_idx = body_lines.len();
            let line = Line::from(vec![
                Span::styled(format!("{arrow} "), theme.fg(ThemeToken::Accent)),
                Span::styled("output", theme.fg(ThemeToken::Muted)),
                Span::styled(
                    format!(
                        " {} {}",
                        if ascii { "|" } else { "·" },
                        plural(out_lines, "line")
                    ),
                    theme.fg(ThemeToken::Dim),
                ),
            ]);
            body_lines.push(if hovered {
                hover_band_line(line, content_w, theme)
            } else {
                line
            });
            body_spots.push(make_spot(
                row_idx,
                0,
                content_w.max(1),
                ACTION_NESTED_FOLD_ROW,
                payload,
                TuiHoverBand::FullLine,
            ));
            if open {
                for mut wrapped in wrap_plain_lines(
                    trimmed_result,
                    theme.fg(ThemeToken::ToolOutput),
                    content_w.saturating_sub(2).max(1),
                ) {
                    wrapped.spans.insert(0, Span::raw("  "));
                    body_lines.push(wrapped);
                }
            }
        }

        if unframed {
            return RenderedView {
                lines: body_lines,
                spots: body_spots,
                background_spans: Vec::new(),
                host_attachments: None,
            };
        }

        let total_calls = run.calls.len() + run.omitted;
        let sep = if ascii { " | " } else { " · " };
        let mut title_spans = Vec::new();
        if icons {
            title_spans.push(Span::styled(
                format!("{} ", tool_kind_icon(tool_name)),
                border_style,
            ));
        }
        title_spans.push(Span::styled(tool_name.to_string(), border_style));
        title_spans.push(Span::styled(
            format!("{sep}{}", plural(total_calls, "call")),
            theme.fg(ThemeToken::Muted),
        ));
        if cfg.show_duration
            && let Some(dur) = format_nested_duration(duration_ms)
        {
            title_spans.push(Span::styled(
                format!("{sep}{dur}"),
                theme.fg(ThemeToken::Dim),
            ));
        }

        let mut opts = TidyFrameOptions::new(cfg.style, available, pad, border_style);
        opts.title_spans = title_spans;
        opts.icons = icons;
        opts.ascii = ascii;
        let (lines, mut spots) = render_tidy_frame_lines(body_lines, &opts, theme);
        let col_shift = pad + 2;
        for mut spot in body_spots {
            spot.line += 1;
            spot.col_start += col_shift;
            spot.col_end += col_shift;
            spots.push(spot);
        }
        RenderedView {
            lines,
            spots,
            background_spans: Vec::new(),
            host_attachments: None,
        }
    }
}

/// Direct Ratatui [`MessageWidgetRenderer`] wrapping custom messages and delegate/subagent
/// notices in tidy frames or horizontal rails.
pub(crate) struct TidyMessageWidgetRenderer {
    ui_state: Arc<TidyUiState>,
}

impl TidyMessageWidgetRenderer {
    pub(crate) fn new(ui_state: Arc<TidyUiState>) -> Self {
        Self { ui_state }
    }
}

impl MessageWidgetRenderer for TidyMessageWidgetRenderer {
    fn revision(&self) -> u64 {
        self.ui_state.revision()
    }

    fn render_message(
        &self,
        entry: &TranscriptEntry,
        width: usize,
        env: &TuiLayoutEnv<'_>,
        host: &dyn TuiHost,
        next: NextMessageWidget<'_>,
    ) -> Option<RenderedView> {
        let cfg = self.ui_state.config();
        if !cfg.enabled || !cfg.frame_messages {
            return next(entry, width, env, host);
        }
        let TranscriptEntryKind::Custom {
            entry: raw_entry,
            fallback,
            is_message: true,
        } = &entry.kind
        else {
            return next(entry, width, env, host);
        };

        let custom_type = raw_entry
            .get("customType")
            .and_then(Value::as_str)
            .unwrap_or("custom");
        let theme = host.theme();
        let ascii = env.icon_set == PresentationIconSet::Ascii || theme.ascii_only();
        let icons = cfg.icons && !ascii;
        let pad = env.pad;
        let available = width.saturating_sub(pad.saturating_mul(2)).max(6);
        let content_w = available.saturating_sub(4).max(4);

        if let Some(label) = notice_label(custom_type, raw_entry) {
            let body_text = notice_body_text(custom_type, raw_entry, fallback, &label);
            let trimmed_body = body_text.trim();
            if label.has_text() || !trimmed_body.is_empty() {
                let border_color = label
                    .tone
                    .map(|tone| pi_plugin::StyleColor::semantic(tone.semantic_color()))
                    .unwrap_or_else(|| {
                        message_border_color(&cfg.message_border_colors, MessageColorKind::Custom)
                    });
                let border_style = theme
                    .resolve_style_color(&border_color)
                    .map(|c| Style::default().fg(c))
                    .unwrap_or_else(|| theme.fg(ThemeToken::Warning));
                let mut title_spans = Vec::new();
                if icons {
                    title_spans.push(Span::styled(
                        tool_kind_icon("subagent").to_string(),
                        border_style,
                    ));
                }
                if let Some(name) = &label.name {
                    if !title_spans.is_empty() {
                        title_spans.push(Span::raw(" "));
                    }
                    title_spans.push(Span::styled(name.clone(), theme.fg(ThemeToken::Text)));
                }
                if let Some(status) = &label.status {
                    if !title_spans.is_empty() {
                        title_spans.push(Span::raw(" "));
                    }
                    title_spans.push(Span::styled(status.clone(), border_style));
                }
                let (mut body_lines, md_attachments, leading_blank, kept_md_rows) =
                    if trimmed_body.is_empty() {
                        (vec![Line::default()], None, 0, 0)
                    } else {
                        let md = host.render_markdown(
                            trimmed_body,
                            MarkdownOpts {
                                width: Some(content_w),
                                padding_x: 0,
                                padding_y: 0,
                                code_block_indent: env.code_block_indent,
                                default_style: Some(theme.fg(ThemeToken::CustomMessageText)),
                                hyperlinks: env.hyperlinks,
                                streaming: false,
                                allow_mermaid: false,
                                show_images: false,
                                chip_prefix: None,
                                run_middleware: false,
                            },
                        );
                        let (mut lines, leading) = trim_blank_line_edges_with_offset(md.lines);
                        if !entry.meta.expanded && lines.len() > 1 {
                            lines.truncate(1);
                        }
                        let kept = lines.len();
                        (lines, md.host_attachments, leading, kept)
                    };
                if body_lines.is_empty() {
                    body_lines.push(Line::default());
                }
                let mut opts = TidyFrameOptions::new(cfg.style, available, pad, border_style);
                opts.title_spans = title_spans;
                opts.icons = icons;
                opts.ascii = ascii;
                let (lines, spots) = render_tidy_frame_lines(body_lines, &opts, theme);
                let host_attachments = host.transform_attachments(
                    md_attachments,
                    opts.attachment_transform(leading_blank, Some(kept_md_rows)),
                );
                return Some(RenderedView {
                    lines,
                    spots,
                    background_spans: Vec::new(),
                    host_attachments,
                });
            }
        }

        let border_color =
            message_border_color(&cfg.message_border_colors, MessageColorKind::Custom);
        let border_style = theme
            .resolve_style_color(&border_color)
            .map(|c| Style::default().fg(c))
            .unwrap_or_else(|| theme.fg(ThemeToken::Warning));
        let glyph = if custom_type.starts_with("subagent") {
            tool_kind_icon("subagent")
        } else {
            message_icon(MessageIconKind::Custom)
        };
        let title = if icons {
            format!("{glyph} [{custom_type}]")
        } else {
            format!("[{custom_type}]")
        };
        let body_text = fallback
            .strip_prefix(&format!("[{custom_type}]\n"))
            .unwrap_or(fallback);
        let md = host.render_markdown(
            body_text,
            MarkdownOpts {
                width: Some(content_w),
                padding_x: 0,
                padding_y: 0,
                code_block_indent: env.code_block_indent,
                default_style: Some(theme.fg(ThemeToken::CustomMessageText)),
                hyperlinks: env.hyperlinks,
                streaming: false,
                allow_mermaid: false,
                show_images: env.show_images,
                chip_prefix: None,
                run_middleware: true,
            },
        );
        let (mut body_lines, leading_blank) = trim_blank_line_edges_with_offset(md.lines);
        let kept_md_rows = body_lines.len();
        if body_lines.is_empty() {
            body_lines.push(Line::default());
        }
        let mut opts = TidyFrameOptions::new(cfg.style, available, pad, border_style);
        opts.title_spans = vec![Span::styled(title, border_style)];
        opts.icons = icons;
        opts.ascii = ascii;
        let (lines, spots) = render_tidy_frame_lines(body_lines, &opts, theme);
        let host_attachments = host.transform_attachments(
            md.host_attachments,
            opts.attachment_transform(leading_blank, Some(kept_md_rows)),
        );
        Some(RenderedView {
            lines,
            spots,
            background_spans: Vec::new(),
            host_attachments,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Standalone tidy card helpers (User, Skill, Shell, Compaction, Branch, Error)
// ─────────────────────────────────────────────────────────────────────────────

/// Renders a framed/railed user message with hugging width, left/right alignment, optional
/// user icon + timestamp, and a clickable copy chip.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_tidy_user_message(
    ui_state: &TidyUiState,
    cfg: &TidyConfig,
    index: usize,
    markdown_text: &str,
    copy_payload: &str,
    timestamp_ms: Option<i64>,
    width: usize,
    env: &TuiLayoutEnv<'_>,
    host: &dyn TuiHost,
) -> Option<RenderedView> {
    let style = cfg.user_message_style.resolve(cfg.style)?;
    let theme = host.theme();
    let pad = env.pad;
    let ascii = env.icon_set == PresentationIconSet::Ascii || theme.ascii_only();
    let icons = cfg.icons && !ascii;
    let available = width.saturating_sub(pad.saturating_mul(2)).max(6);
    let text_wrap_w = cfg
        .user_message_max_width
        .text_width(available)
        .min(available.saturating_sub(4).max(1));

    let rendered = host.render_markdown(
        markdown_text,
        MarkdownOpts {
            width: Some(text_wrap_w),
            padding_x: 0,
            padding_y: 0,
            code_block_indent: env.code_block_indent,
            default_style: Some(theme.fg(ThemeToken::UserMessageText)),
            hyperlinks: env.hyperlinks,
            streaming: false,
            allow_mermaid: true,
            show_images: env.show_images,
            chip_prefix: None,
            run_middleware: true,
        },
    );
    let (trimmed_lines, leading_blank) = trim_blank_line_edges_with_offset(rendered.lines);
    let kept_md_rows = trimmed_lines.len();
    let body_lines = if trimmed_lines.is_empty() {
        vec![Line::default()]
    } else {
        trimmed_lines
    };

    let border_style = theme.resolve_color_or(&cfg.message_border_colors.user, ThemeToken::Border);
    let time_str = if icons && cfg.user_message_time {
        timestamp_ms
            .map(|ts| format_message_time(ts, &cfg.message_time_format, env.now_ms))
            .filter(|s| !s.is_empty())
    } else {
        None
    };

    let identity = if icons {
        vec![Span::styled(MESSAGE_ICON_USER.to_string(), border_style)]
    } else {
        Vec::new()
    };

    let (title_spans, lead) = if !identity.is_empty() || time_str.is_some() {
        message_header_spans(
            theme,
            border_style,
            identity,
            time_str.as_deref(),
            cfg.message_header_style,
            available,
        )
    } else {
        (Vec::new(), 1)
    };

    let chip_id = format!("user:{index}");
    let (copy_lbl, _) = chip_labels(icons);
    let label_with_chip_w = spans_width(&title_spans)
        + usize::from(!title_spans.is_empty())
        + UnicodeWidthStr::width(copy_lbl);
    let outer_width = if cfg.user_message_fill {
        available
    } else {
        hug_content_width(&body_lines, available, label_with_chip_w)
    };

    let chip_hovered =
        hovered_copy_chip_id(env.hovered_spot.as_ref()).as_deref() == Some(chip_id.as_str());
    let chip_copied = ui_state
        .active_copied_chip(Instant::now())
        .is_some_and(|(id, _)| id == chip_id);

    let mut opts = TidyFrameOptions::new(style, outer_width, pad, border_style);
    opts.total_width = available;
    opts.align = cfg.user_message_align;
    opts.lead = lead;
    opts.title_spans = title_spans;
    opts.copy_chip = Some((chip_id, copy_payload.to_string()));
    opts.icons = icons;
    opts.ascii = ascii;
    opts.chip_hovered = chip_hovered;
    opts.chip_copied = chip_copied;

    let (lines, spots) = render_tidy_frame_lines(body_lines, &opts, theme);
    let host_attachments = host.transform_attachments(
        rendered.host_attachments,
        opts.attachment_transform(leading_blank, Some(kept_md_rows)),
    );
    Some(RenderedView {
        lines,
        spots,
        background_spans: Vec::new(),
        host_attachments,
    })
}

/// Renders a unified `/skill:<name>` prompt card (adopting its immediately trailing User message).
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_tidy_skill_invocation(
    ui_state: &TidyUiState,
    cfg: &TidyConfig,
    index: usize,
    name: &str,
    content: &str,
    paired_user: Option<&str>,
    expanded: bool,
    timestamp_ms: Option<i64>,
    width: usize,
    env: &TuiLayoutEnv<'_>,
    host: &dyn TuiHost,
) -> RenderedView {
    let theme = host.theme();
    let pad = env.pad;
    let ascii = env.icon_set == PresentationIconSet::Ascii || theme.ascii_only();
    let chevron = if expanded {
        if ascii { "v" } else { "▾" }
    } else if ascii {
        ">"
    } else {
        "▸"
    };
    let typed_suffix = paired_user
        .map(|msg| format!("\n\n{msg}"))
        .unwrap_or_default();
    let prompt_text = if expanded {
        format!("/skill:{name} {chevron}{typed_suffix}\n\n---\n\n{content}")
    } else {
        format!("/skill:{name} {chevron}{typed_suffix}")
    };
    let copy_payload = if let Some(msg) = paired_user {
        format!("/skill:{name} {msg}")
    } else {
        format!("/skill:{name}")
    };
    let mut view = render_tidy_user_message(
        ui_state,
        cfg,
        index,
        &prompt_text,
        &copy_payload,
        timestamp_ms,
        width,
        env,
        host,
    )
    .unwrap_or_else(|| {
        host.render_markdown(
            &prompt_text,
            MarkdownOpts {
                width: Some(width),
                padding_x: pad,
                padding_y: 1,
                code_block_indent: env.code_block_indent,
                default_style: Some(theme.fg(ThemeToken::UserMessageText)),
                hyperlinks: env.hyperlinks,
                streaming: false,
                allow_mermaid: true,
                show_images: env.show_images,
                chip_prefix: None,
                run_middleware: true,
            },
        )
    });
    if view.lines.len() >= 2 {
        view.spots.push(make_spot(
            1,
            pad,
            width.saturating_sub(pad).max(pad + 1),
            ACTION_SKILL_TOGGLE,
            index.to_string(),
            TuiHoverBand::None,
        ));
    }
    view
}

/// Renders a deduplicated tidy error frame (`error` or `error ×N`).
pub(crate) fn render_tidy_error_card(
    cfg: &TidyConfig,
    text: &str,
    count: usize,
    width: usize,
    env: &TuiLayoutEnv<'_>,
    host: &dyn TuiHost,
) -> RenderedView {
    let theme = host.theme();
    let pad = env.pad;
    let ascii = env.icon_set == PresentationIconSet::Ascii || theme.ascii_only();
    let available = width.saturating_sub(pad.saturating_mul(2)).max(6);
    let inner_width = available.saturating_sub(4).max(1);
    let err_style = theme.fg(ThemeToken::Error);
    let wrapped = wrap_plain_lines(text, err_style, inner_width);
    let trimmed = trim_blank_line_edges(wrapped);
    let title = if count > 1 {
        if ascii {
            format!("error x{count}")
        } else {
            format!("error ×{count}")
        }
    } else {
        "error".to_string()
    };
    let mut opts = TidyFrameOptions::new(cfg.style, available, pad, err_style);
    opts.title_spans = vec![Span::styled(title, err_style)];
    opts.icons = cfg.icons && !ascii;
    opts.ascii = ascii;
    let (lines, spots) = render_tidy_frame_lines(trimmed, &opts, theme);
    RenderedView {
        lines,
        spots,
        background_spans: Vec::new(),
        host_attachments: None,
    }
}

/// Renders a framed/railed interactive `!` / `!!` shell run card.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_tidy_shell_card(
    cfg: &TidyConfig,
    command: &str,
    output: &str,
    excluded_from_context: bool,
    state: &TranscriptShellState,
    expanded: bool,
    width: usize,
    env: &TuiLayoutEnv<'_>,
    host: &dyn TuiHost,
) -> RenderedView {
    let theme = host.theme();
    let pad = env.pad;
    let ascii = env.icon_set == PresentationIconSet::Ascii || theme.ascii_only();
    let icons = cfg.icons && !ascii;
    let available = width.saturating_sub(pad.saturating_mul(2)).max(6);
    let inner_width = available.saturating_sub(4).max(1);
    let border_style = if excluded_from_context {
        theme.fg(ThemeToken::Dim)
    } else {
        theme.resolve_color_or(&cfg.message_border_colors.user, ThemeToken::Border)
    };

    let mut cmd_spans = Vec::new();
    if icons {
        cmd_spans.push(Span::styled(format!("{MESSAGE_ICON_USER} "), border_style));
    }
    cmd_spans.push(Span::styled(
        if excluded_from_context { "!! " } else { "! " },
        border_style.add_modifier(Modifier::BOLD),
    ));
    if cfg.highlight_bash {
        for span in highlight_bash_spans(command) {
            cmd_spans.push(Span::styled(
                span.text,
                theme.resolve_view_style(&span.style),
            ));
        }
    } else {
        cmd_spans.push(Span::styled(
            command.to_string(),
            theme.fg(ThemeToken::Text),
        ));
    }

    let mut body = vec![Line::from(cmd_spans)];
    let trimmed_out = output.trim_end();
    if !trimmed_out.is_empty() {
        body.push(Line::default());
        let raw_lines: Vec<&str> = trimmed_out.lines().collect();
        let limit = if expanded { usize::MAX } else { 20 };
        let shown = if raw_lines.len() > limit {
            let skipped = raw_lines.len() - limit;
            body.push(Line::from(Span::styled(
                format!(
                    "{} ({skipped} earlier lines, {} to expand)",
                    if ascii { "..." } else { "…" },
                    env.expand_hint
                ),
                theme.fg(ThemeToken::Dim),
            )));
            &raw_lines[skipped..]
        } else {
            &raw_lines[..]
        };
        for raw in shown {
            body.extend(wrap_plain_lines(
                raw,
                theme.fg(ThemeToken::ToolOutput),
                inner_width,
            ));
        }
    }
    match state {
        TranscriptShellState::Running => {
            body.push(Line::from(Span::styled(
                "Running...",
                theme.fg(ThemeToken::Warning),
            )));
        }
        TranscriptShellState::Finished {
            exit_code,
            cancelled,
            timed_out,
            truncated,
        } => {
            if *cancelled {
                body.push(Line::from(Span::styled(
                    "Command cancelled",
                    theme.fg(ThemeToken::Warning),
                )));
            } else if *timed_out {
                body.push(Line::from(Span::styled(
                    "Command timed out",
                    theme.fg(ThemeToken::Error),
                )));
            } else if let Some(code) = exit_code
                && *code != 0
            {
                body.push(Line::from(Span::styled(
                    format!("Command exited with code {code}"),
                    theme.fg(ThemeToken::Error),
                )));
            }
            if *truncated {
                body.push(Line::from(Span::styled(
                    "[Output truncated]",
                    theme.fg(ThemeToken::Dim),
                )));
            }
        }
        TranscriptShellState::Failed(err) => {
            body.push(Line::from(Span::styled(
                err.clone(),
                theme.fg(ThemeToken::Error),
            )));
        }
    }

    let mut opts = TidyFrameOptions::new(cfg.style, available, pad, border_style);
    opts.icons = icons;
    opts.ascii = ascii;
    let (lines, spots) = render_tidy_frame_lines(body, &opts, theme);
    RenderedView {
        lines,
        spots,
        background_spans: Vec::new(),
        host_attachments: None,
    }
}

/// Renders a framed/railed `[compaction]` or `[branch]` summary card.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_tidy_summary_card(
    cfg: &TidyConfig,
    kind: &str,
    collapsed_summary: &str,
    expanded_markdown: &str,
    expanded: bool,
    width: usize,
    env: &TuiLayoutEnv<'_>,
    host: &dyn TuiHost,
) -> RenderedView {
    let theme = host.theme();
    let pad = env.pad;
    let ascii = env.icon_set == PresentationIconSet::Ascii || theme.ascii_only();
    let icons = cfg.icons && !ascii;
    let available = width.saturating_sub(pad.saturating_mul(2)).max(6);
    let inner_w = available.saturating_sub(4).max(1);
    let (color_name, fallback_token, icon_kind) = match kind {
        "compaction" => (
            cfg.message_border_colors.compaction.as_str(),
            ThemeToken::CustomMessageLabel,
            MessageIconKind::Compaction,
        ),
        "branch" => (
            cfg.message_border_colors.branch.as_str(),
            ThemeToken::MdCode,
            MessageIconKind::Branch,
        ),
        _ => (
            cfg.message_border_colors.custom.as_str(),
            ThemeToken::Warning,
            MessageIconKind::Custom,
        ),
    };
    let border_style = theme.resolve_color_or(color_name, fallback_token);
    let mut title_spans = Vec::new();
    if icons {
        title_spans.push(Span::styled(
            format!("{} ", message_icon(icon_kind)),
            border_style,
        ));
    }
    title_spans.push(Span::styled(format!("[{kind}]"), border_style));

    let mut body = Vec::new();
    let mut md_attachments = None;
    let mut leading_blank = 0usize;
    let mut kept_md_rows = 0usize;
    if expanded {
        let md = host.render_markdown(
            expanded_markdown,
            MarkdownOpts {
                width: Some(inner_w),
                padding_x: 0,
                padding_y: 0,
                code_block_indent: env.code_block_indent,
                default_style: Some(theme.fg(ThemeToken::CustomMessageText)),
                hyperlinks: env.hyperlinks,
                streaming: false,
                allow_mermaid: false,
                show_images: false,
                chip_prefix: None,
                run_middleware: false,
            },
        );
        let (trimmed, leading) = trim_blank_line_edges_with_offset(md.lines);
        leading_blank = leading;
        kept_md_rows = trimmed.len();
        md_attachments = md.host_attachments;
        body.extend(trimmed);
    } else {
        body.push(Line::from(vec![
            Span::styled(
                collapsed_summary.to_string(),
                theme.fg(ThemeToken::CustomMessageText),
            ),
            Span::styled(
                format!(" ({} to expand)", env.expand_hint),
                theme.fg(ThemeToken::Dim),
            ),
        ]));
    }
    if body.is_empty() {
        body.push(Line::default());
    }

    let mut opts = TidyFrameOptions::new(cfg.style, available, pad, border_style);
    opts.title_spans = title_spans;
    opts.icons = icons;
    opts.ascii = ascii;
    let (lines, spots) = render_tidy_frame_lines(body, &opts, theme);
    let host_attachments = host.transform_attachments(
        md_attachments,
        opts.attachment_transform(leading_blank, Some(kept_md_rows)),
    );
    RenderedView {
        lines,
        spots,
        background_spans: Vec::new(),
        host_attachments,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tool body helpers
// ─────────────────────────────────────────────────────────────────────────────

fn fold_arrow(open: bool, hovered: bool, ascii: bool) -> &'static str {
    if open {
        if ascii { "v" } else { "▾" }
    } else if hovered {
        if ascii { ">" } else { "▶" }
    } else if ascii {
        ">"
    } else {
        "▸"
    }
}

fn plural(n: usize, one: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {one}s")
    }
}

fn format_compact_duration(ms: f64) -> Option<String> {
    if !ms.is_finite() || ms < 0.0 {
        return None;
    }
    if ms < 1_000.0 {
        Some(format!("{}ms", ms.round() as u64))
    } else if ms < 60_000.0 {
        Some(format!("{:.1}s", ms / 1_000.0))
    } else {
        let secs = (ms / 1_000.0).round() as u64;
        Some(format!("{}m{:02}s", secs / 60, secs % 60))
    }
}

fn format_nested_duration(ms: Option<f64>) -> Option<String> {
    let ms = ms.filter(|v| v.is_finite() && *v >= 0.0)?;
    if ms < 1_000.0 {
        Some(format!("{}ms", ms.round() as u64))
    } else {
        Some(format!("{:.1}s", ms / 1_000.0))
    }
}

fn tool_path_arg(args: &Value) -> Option<&str> {
    args.get("file_path")
        .or_else(|| args.get("filePath"))
        .or_else(|| args.get("path"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

#[allow(clippy::too_many_arguments)]
fn build_tool_title_spans(
    tool_name: &str,
    args: &Value,
    is_partial: bool,
    duration_ms: Option<f64>,
    cfg: &TidyConfig,
    border_style: Style,
    icons: bool,
    ascii: bool,
    cwd: &str,
    theme: &dyn TuiTheme,
) -> (Vec<Span<'static>>, Option<String>) {
    let sep = if ascii { " | " } else { " · " };
    let mut spans = Vec::new();
    let mut copy_text = None;

    if is_path_arg_tool(tool_name)
        && let Some(raw_path) = tool_path_arg(args)
    {
        let display_path = shorten_display_path(raw_path, cwd);
        copy_text = Some(raw_path.to_string());
        if icons {
            spans.push(Span::styled(
                format!("{} ", tool_kind_icon(tool_name)),
                border_style,
            ));
            if let Some(entry) = file_icon(raw_path) {
                spans.push(Span::styled(
                    format!("{} ", entry.icon),
                    Style::default().fg(theme.rgb(entry.rgb.0, entry.rgb.1, entry.rgb.2)),
                ));
            }
        }
        spans.push(Span::styled(tool_name.to_string(), border_style));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(display_path, theme.fg(ThemeToken::Text)));
    } else {
        if icons {
            spans.push(Span::styled(
                format!("{} ", tool_kind_icon(tool_name)),
                border_style,
            ));
        }
        spans.push(Span::styled(tool_name.to_string(), border_style));
    }

    if cfg.show_duration
        && let Some(ms) = duration_ms
        && let Some(formatted) = format_compact_duration(ms)
    {
        let badge = if is_partial {
            format!("running {formatted}")
        } else {
            formatted
        };
        spans.push(Span::styled(
            format!("{sep}{badge}"),
            theme.fg(ThemeToken::Dim),
        ));
    } else if is_partial {
        spans.push(Span::styled(
            format!("{sep}running"),
            theme.fg(ThemeToken::Dim),
        ));
    }

    (spans, copy_text)
}

fn extract_result_text(output: Option<&str>, render_result: Option<&Value>) -> String {
    if let Some(blocks) = render_result
        .and_then(|res| res.get("content"))
        .and_then(Value::as_array)
    {
        let mut texts = Vec::new();
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("text")
                && let Some(text) = block.get("text").and_then(Value::as_str)
            {
                texts.push(text.replace('\r', ""));
            }
        }
        if !texts.is_empty() {
            return texts.join("\n");
        }
    }
    output.map(|s| s.replace('\r', "")).unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
fn render_tidy_bash_body(
    tool_name: &str,
    args: &Value,
    result_text: &str,
    is_error: bool,
    error_message: Option<&str>,
    expanded: bool,
    cfg: &TidyConfig,
    width: usize,
    ascii: bool,
    env: &TuiLayoutEnv<'_>,
    theme: &dyn TuiTheme,
) -> RenderedView {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let prompt = if tool_name == "powershell" {
        "PS> "
    } else {
        "$ "
    };
    let prompt_style = theme.fg(ThemeToken::ToolTitle).add_modifier(Modifier::BOLD);
    let timeout_suffix = args
        .get("timeout")
        .and_then(Value::as_u64)
        .map(|t| format!(" (timeout {t}s)"));

    if let Some(command) = args
        .get("command")
        .and_then(Value::as_str)
        .map(|s| s.replace('\r', ""))
        .filter(|s| !s.trim().is_empty())
    {
        if cfg.highlight_bash {
            if expanded {
                let mut cmd_lines = highlight_bash_lines(&command);
                let first = if cmd_lines.is_empty() {
                    Vec::new()
                } else {
                    cmd_lines.remove(0)
                };
                let mut head = vec![Span::styled(prompt.to_string(), prompt_style)];
                for s in first {
                    head.push(Span::styled(s.text, theme.resolve_view_style(&s.style)));
                }
                if let Some(ref t) = timeout_suffix {
                    head.push(Span::styled(t.clone(), theme.fg(ThemeToken::Muted)));
                }
                lines.push(Line::from(head));
                for extra in cmd_lines {
                    let row = extra
                        .into_iter()
                        .map(|s| Span::styled(s.text, theme.resolve_view_style(&s.style)))
                        .collect::<Vec<_>>();
                    lines.push(Line::from(row));
                }
            } else {
                let collapsed = collapse_bash_command(&command, COLLAPSED_COMMAND_CHARS);
                let mut head = vec![Span::styled(prompt.to_string(), prompt_style)];
                for s in highlight_bash_spans(&collapsed.head) {
                    head.push(Span::styled(s.text, theme.resolve_view_style(&s.style)));
                }
                if collapsed.hidden_lines > 0 || collapsed.truncated_chars {
                    let mut parts = Vec::new();
                    if collapsed.hidden_lines > 0 {
                        parts.push(format!("+{} more lines", collapsed.hidden_lines));
                    }
                    if collapsed.truncated_chars {
                        parts.push("truncated".to_string());
                    }
                    head.push(Span::styled(
                        format!(" ({}, {})", parts.join(", "), env.expand_hint),
                        theme.fg(ThemeToken::Muted),
                    ));
                }
                if let Some(ref t) = timeout_suffix {
                    head.push(Span::styled(t.clone(), theme.fg(ThemeToken::Muted)));
                }
                lines.push(Line::from(head));
            }
        } else {
            let mut head = vec![
                Span::styled(prompt.to_string(), prompt_style),
                Span::styled(
                    command.lines().next().unwrap_or("").to_string(),
                    theme.fg(ThemeToken::Text),
                ),
            ];
            if let Some(ref t) = timeout_suffix {
                head.push(Span::styled(t.clone(), theme.fg(ThemeToken::Muted)));
            }
            lines.push(Line::from(head));
        }
    }

    let trimmed = result_text.trim();
    if !trimmed.is_empty() {
        let out_style = if is_error {
            theme.fg(ThemeToken::Error)
        } else {
            theme.fg(ThemeToken::ToolOutput)
        };
        let all_lines: Vec<&str> = trimmed.lines().collect();
        if !expanded && !is_error {
            if cfg.bash_result_lines == 0 {
                let ell = if ascii { "..." } else { "…" };
                lines.push(Line::from(Span::styled(
                    format!(
                        "{ell} ({} line{}, {} to expand)",
                        all_lines.len(),
                        if all_lines.len() == 1 { "" } else { "s" },
                        env.expand_hint
                    ),
                    theme.fg(ThemeToken::Dim),
                )));
            } else {
                let keep = cfg.bash_result_lines;
                if all_lines.len() > keep {
                    let skipped = all_lines.len() - keep;
                    lines.push(Line::from(Span::styled(
                        format!(
                            "{} ({skipped} earlier line{}, {} to expand)",
                            if ascii { "..." } else { "…" },
                            if skipped == 1 { "" } else { "s" },
                            env.expand_hint
                        ),
                        theme.fg(ThemeToken::Dim),
                    )));
                    for raw in &all_lines[skipped..] {
                        lines.extend(wrap_plain_lines(raw, out_style, width));
                    }
                } else {
                    for raw in &all_lines {
                        lines.extend(wrap_plain_lines(raw, out_style, width));
                    }
                }
            }
        } else {
            for raw in &all_lines {
                lines.extend(wrap_plain_lines(raw, out_style, width));
            }
        }
    } else if is_error && let Some(err) = error_message.filter(|s| !s.trim().is_empty()) {
        lines.extend(wrap_plain_lines(
            err.trim(),
            theme.fg(ThemeToken::Error),
            width,
        ));
    }

    RenderedView::from_lines(lines)
}

#[allow(clippy::too_many_arguments)]
fn render_tidy_edit_body(
    _tool_name: &str,
    args: &Value,
    render_result: Option<&Value>,
    preview_diff: Option<&str>,
    result_text: &str,
    is_error: bool,
    error_message: Option<&str>,
    expanded: bool,
    cfg: &TidyConfig,
    width: usize,
    _env: &TuiLayoutEnv<'_>,
    host: &dyn TuiHost,
) -> Option<RenderedView> {
    let raw_diff = render_result
        .and_then(|r| r.get("details"))
        .and_then(|d| d.get("diff"))
        .and_then(Value::as_str)
        .or(preview_diff);
    let diff = raw_diff?;
    let trimmed = if cfg.diff_context < 4 {
        trim_diff_context(diff, cfg.diff_context)
    } else {
        diff.to_string()
    };
    let file_path = tool_path_arg(args);
    let mut lines = host.render_diff(DiffRenderRequest {
        diff: &trimmed,
        file_path,
        width,
        split: cfg.split_diff,
        split_min_width: cfg.split_diff_min_width,
        max_lines: (!expanded).then_some(cfg.diff_lines),
        context_lines: Some(cfg.diff_context),
        show_expand_hint: !expanded,
    })?;
    if is_error {
        let msg = error_message
            .filter(|s| !s.trim().is_empty())
            .or_else(|| (!result_text.trim().is_empty()).then_some(result_text.trim()));
        if let Some(m) = msg {
            lines.extend(wrap_plain_lines(
                m,
                host.theme().fg(ThemeToken::Error),
                width,
            ));
        }
    }
    Some(RenderedView::from_lines(lines))
}

#[allow(clippy::too_many_arguments)]
fn render_tidy_write_body(
    args: &Value,
    fallback_detail: Option<&str>,
    result_text: &str,
    is_error: bool,
    error_message: Option<&str>,
    expanded: bool,
    cfg: &TidyConfig,
    width: usize,
    env: &TuiLayoutEnv<'_>,
    host: &dyn TuiHost,
) -> Option<RenderedView> {
    let path = tool_path_arg(args).or(fallback_detail).unwrap_or_default();
    let content = args
        .get("content")
        .and_then(Value::as_str)
        .map(|s| s.replace('\r', ""))
        .unwrap_or_default();
    let theme = host.theme();
    let limit = cfg.write_lines;
    let total = content.lines().count();

    if !expanded && limit == 0 {
        let mut lines = Vec::new();
        if total > 0 {
            lines.push(Line::from(Span::styled(
                format!("... ({total} lines hidden, {} to expand)", env.expand_hint),
                theme.fg(ThemeToken::Dim),
            )));
        }
        if is_error
            && let Some(err) = error_message
                .filter(|s| !s.trim().is_empty())
                .or_else(|| (!result_text.trim().is_empty()).then_some(result_text.trim()))
        {
            lines.extend(wrap_plain_lines(err, theme.fg(ThemeToken::Error), width));
        }
        return Some(RenderedView::from_lines(lines));
    }

    if content.trim().is_empty() {
        return None;
    }

    let mut md_attachments = None;
    let mut md_leading_blank = 0usize;
    let mut lines: Vec<Line<'static>> = if cfg.render_markdown && is_markdown_path(path) {
        let md = host.render_markdown(
            &content,
            MarkdownOpts {
                width: Some(width),
                padding_x: 0,
                padding_y: 0,
                code_block_indent: env.code_block_indent,
                default_style: None,
                hyperlinks: env.hyperlinks,
                streaming: false,
                allow_mermaid: true,
                show_images: env.show_images,
                chip_prefix: None,
                run_middleware: true,
            },
        );
        let (trimmed, leading) = trim_blank_line_edges_with_offset(md.lines);
        md_leading_blank = leading;
        md_attachments = md.host_attachments;
        trimmed
    } else if cfg.render_latex && is_latex_path(path) {
        host.render_latex(&content, true, width)
    } else {
        let ext = path
            .rsplit(['/', '\\'])
            .next()
            .and_then(|n| n.rsplit_once('.'))
            .map_or("", |(_, e)| e);
        host.highlight_code(ext, &content)
    };

    let mut kept_md_rows = lines.len();
    if !expanded && lines.len() > limit {
        let hidden = lines.len() - limit;
        lines.truncate(limit);
        kept_md_rows = limit;
        lines.push(Line::from(Span::styled(
            format!(
                "... ({hidden} more lines, {total} total, {} to expand)",
                env.expand_hint
            ),
            theme.fg(ThemeToken::Dim),
        )));
    }
    if is_error
        && let Some(err) = error_message
            .filter(|s| !s.trim().is_empty())
            .or_else(|| (!result_text.trim().is_empty()).then_some(result_text.trim()))
    {
        lines.extend(wrap_plain_lines(err, theme.fg(ThemeToken::Error), width));
    }
    let host_attachments = host.transform_attachments(
        md_attachments,
        AttachmentTransform {
            skip_rows: md_leading_blank,
            max_rows: Some(kept_md_rows),
            ..AttachmentTransform::default()
        },
    );
    Some(RenderedView {
        lines,
        spots: Vec::new(),
        background_spans: Vec::new(),
        host_attachments,
    })
}

#[allow(clippy::too_many_arguments)]
fn render_tidy_read_body(
    args: &Value,
    fallback_detail: Option<&str>,
    result_text: &str,
    is_error: bool,
    expanded: bool,
    cfg: &TidyConfig,
    width: usize,
    env: &TuiLayoutEnv<'_>,
    host: &dyn TuiHost,
) -> Option<RenderedView> {
    if !expanded || is_error {
        return None;
    }
    let path = tool_path_arg(args).or(fallback_detail).unwrap_or_default();
    let is_md = cfg.render_markdown && is_markdown_path(path);
    let is_tex = cfg.render_latex && is_latex_path(path);
    if !is_md && !is_tex {
        return None;
    }
    let trimmed = result_text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (body_text, notice) = split_read_continuation(trimmed);
    let mut view = if is_md {
        let md = host.render_markdown(
            body_text,
            MarkdownOpts {
                width: Some(width),
                padding_x: 0,
                padding_y: 0,
                code_block_indent: env.code_block_indent,
                default_style: None,
                hyperlinks: env.hyperlinks,
                streaming: false,
                allow_mermaid: true,
                show_images: env.show_images,
                chip_prefix: None,
                run_middleware: true,
            },
        );
        let (trimmed, leading_blank) = trim_blank_line_edges_with_offset(md.lines);
        let kept_md_rows = trimmed.len();
        let host_attachments = host.transform_attachments(
            md.host_attachments,
            AttachmentTransform {
                skip_rows: leading_blank,
                max_rows: Some(kept_md_rows),
                ..AttachmentTransform::default()
            },
        );
        RenderedView {
            lines: trimmed,
            spots: md.spots,
            background_spans: Vec::new(),
            host_attachments,
        }
    } else {
        RenderedView::from_lines(host.render_latex(body_text, true, width))
    };
    if let Some(notice_text) = notice {
        view.lines.push(Line::from(Span::styled(
            notice_text.to_string(),
            host.theme().fg(ThemeToken::Warning),
        )));
    }
    Some(view)
}

fn split_read_continuation(text: &str) -> (&str, Option<&str>) {
    if let Some(idx) = text
        .rfind("\n\n[Showing lines ")
        .or_else(|| text.rfind("\n\n[Output truncated"))
    {
        (&text[..idx], Some(text[idx + 2..].trim()))
    } else {
        (text, None)
    }
}

#[allow(clippy::too_many_arguments)]
fn fallback_tool_body(
    tool_name: &str,
    args: &Value,
    fallback_detail: Option<&str>,
    result_text: &str,
    is_error: bool,
    error_message: Option<&str>,
    expanded: bool,
    width: usize,
    theme: &dyn TuiTheme,
) -> RenderedView {
    let mut lines = Vec::new();
    let mut head = vec![Span::styled(
        tool_name.to_string(),
        theme.fg(ThemeToken::ToolTitle).add_modifier(Modifier::BOLD),
    )];
    if let Some(summary) = compact_args_summary(args, fallback_detail) {
        head.push(Span::raw(" "));
        head.push(Span::styled(summary, theme.fg(ThemeToken::Muted)));
    }
    lines.push(Line::from(head));

    let trimmed = result_text.trim();
    if !trimmed.is_empty() {
        let style = if is_error {
            theme.fg(ThemeToken::Error)
        } else {
            theme.fg(ThemeToken::ToolOutput)
        };
        let all: Vec<&str> = trimmed.lines().collect();
        let limit = if expanded || is_error { all.len() } else { 5 };
        for raw in all.iter().take(limit) {
            lines.extend(wrap_plain_lines(raw, style, width));
        }
    } else if is_error && let Some(err) = error_message.filter(|s| !s.trim().is_empty()) {
        lines.extend(wrap_plain_lines(
            err.trim(),
            theme.fg(ThemeToken::Error),
            width,
        ));
    }
    RenderedView::from_lines(lines)
}

fn compact_args_summary(args: &Value, fallback_detail: Option<&str>) -> Option<String> {
    if let Some(obj) = args.as_object()
        && !obj.is_empty()
    {
        let mut parts = Vec::new();
        for (key, value) in obj.iter().take(3) {
            let rendered = match value {
                Value::String(s) => {
                    let first = s.lines().next().unwrap_or_default().trim();
                    truncate_chars(first, 40)
                }
                Value::Bool(b) => b.to_string(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            };
            if !rendered.is_empty() {
                parts.push(format!("{key}={rendered}"));
            }
        }
        if !parts.is_empty() {
            return Some(parts.join(" "));
        }
    }
    fallback_detail
        .map(str::trim)
        .filter(|detail| !detail.is_empty())
        .map(|detail| truncate_chars(detail, 60))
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
