//! Declarative `Presentation` IR middleware and box-border copy cleaner for `pi-plugin-tidy`.

use pi_plugin::{
    FrameStyle, MessagePresentationContext, MessagePresenter, Presentation, PresentationIconSet,
    SemanticColor, StatusIcon, StyleColor, ToolPresentationContext, ToolPresenter, ViewBlock,
    ViewLine, ViewSpan, ViewStyle,
};
use serde_json::Value;

use crate::bash_highlight::{
    COLLAPSED_COMMAND_CHARS, collapse_bash_command, highlight_bash_lines, highlight_bash_spans,
};
use crate::colors::{MessageColorKind, message_border_color, tool_border_color};
use crate::config::{TidyConfig, TidyStyle};
use crate::diff_context::trim_diff_context;
use crate::extension_notice::{notice_body_text, notice_label, notice_text};
use crate::icons::{
    MessageIconKind, file_icon, is_path_arg_tool, message_icon, shorten_display_path,
    tool_kind_icon,
};
use crate::nested_calls::{nested_run_of, present_nested_tool};

/// Outer middleware wrapping built-in, MCP, and third-party tool presentations for headless
/// or cross-frontend `Presentation` IR consumers. When the Ratatui TUI is active, direct
/// [`crate::tui::tools::TidyToolWidgetRenderer`] owns tool rendering and this middleware
/// transparently defers to `next()`.
#[derive(Clone)]
pub struct TidyToolPresenter {
    config: TidyConfig,
    #[cfg(feature = "ratatui")]
    ui_state: Option<std::sync::Arc<crate::tui::state::TidyUiState>>,
}

impl std::fmt::Debug for TidyToolPresenter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TidyToolPresenter")
            .field("config", &self.config)
            .finish()
    }
}

impl TidyToolPresenter {
    pub fn new(config: TidyConfig) -> Self {
        Self {
            config,
            #[cfg(feature = "ratatui")]
            ui_state: None,
        }
    }

    #[cfg(feature = "ratatui")]
    pub(crate) fn with_ui_state(
        mut self,
        ui_state: std::sync::Arc<crate::tui::state::TidyUiState>,
    ) -> Self {
        self.ui_state = Some(ui_state);
        self
    }

    fn effective_config(&self) -> Option<TidyConfig> {
        #[cfg(feature = "ratatui")]
        if let Some(ref state) = self.ui_state {
            if state.is_tui_active() {
                return None;
            }
            let cfg = state.config();
            return cfg.enabled.then_some(cfg);
        }
        self.config.enabled.then(|| self.config.clone())
    }
}

impl ToolPresenter for TidyToolPresenter {
    fn matches_tool(&self, _tool_name: &str) -> bool {
        true
    }

    fn subscribes_to_activities(&self, _tool_name: &str) -> bool {
        false
    }

    fn present_tool(
        &self,
        ctx: &ToolPresentationContext<'_>,
        next: &dyn Fn() -> Option<Presentation>,
    ) -> Option<Presentation> {
        let Some(cfg) = self.effective_config() else {
            return next();
        };
        if let Some(run) = nested_run_of(ctx.render_result)
            && (!run.calls.is_empty() || run.omitted > 0)
        {
            let text = extract_text(ctx);
            return Some(present_nested_tool(ctx, &run, &cfg, &text));
        }

        let mut doc = next().unwrap_or_else(|| fallback_tool_presentation(ctx));
        let ascii = ctx.preferences.icon_set == PresentationIconSet::Ascii;
        let icons = cfg.icons && !ascii;

        if cfg.icons && doc.icon.is_none() {
            doc.icon = Some(status_icon_for_tool(ctx, ascii));
        }

        match ctx.tool_name {
            "bash" | "powershell" => apply_shell_enhancements(&mut doc, ctx, &cfg, ascii),
            "write" => apply_write_enhancements(&mut doc, ctx, &cfg),
            "read" => apply_read_enhancements(&mut doc, ctx, &cfg),
            "edit" | "hashline_edit" => apply_edit_enhancements(&mut doc, ctx, &cfg),
            _ => {}
        }

        let border_color = tool_border_color(&cfg, ctx.tool_name, ctx.is_partial(), ctx.is_error);
        let (title_plain, _title_line, _copy_text) =
            build_tool_title(ctx, &cfg, &border_color, icons, ascii);
        doc.frame = match cfg.style {
            TidyStyle::Frame => FrameStyle::Bordered {
                title: Some(title_plain),
                color: border_color,
            },
            TidyStyle::Rail => FrameStyle::Rail {
                color: border_color,
            },
        };

        Some(doc)
    }
}

/// Outer middleware applying tidy frames & structured subagent notice cards to custom messages
/// for headless / cross-frontend consumers.
#[derive(Clone)]
pub struct TidyMessagePresenter {
    config: TidyConfig,
    #[cfg(feature = "ratatui")]
    ui_state: Option<std::sync::Arc<crate::tui::state::TidyUiState>>,
}

impl std::fmt::Debug for TidyMessagePresenter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TidyMessagePresenter")
            .field("config", &self.config)
            .finish()
    }
}

impl TidyMessagePresenter {
    pub fn new(config: TidyConfig) -> Self {
        Self {
            config,
            #[cfg(feature = "ratatui")]
            ui_state: None,
        }
    }

    #[cfg(feature = "ratatui")]
    pub(crate) fn with_ui_state(
        mut self,
        ui_state: std::sync::Arc<crate::tui::state::TidyUiState>,
    ) -> Self {
        self.ui_state = Some(ui_state);
        self
    }

    fn effective_config(&self) -> Option<TidyConfig> {
        #[cfg(feature = "ratatui")]
        if let Some(ref state) = self.ui_state {
            if state.is_tui_active() {
                return None;
            }
            let cfg = state.config();
            return (cfg.enabled && cfg.frame_messages).then_some(cfg);
        }
        (self.config.enabled && self.config.frame_messages).then(|| self.config.clone())
    }
}

impl MessagePresenter for TidyMessagePresenter {
    fn matches_custom_type(&self, _custom_type: &str) -> bool {
        true
    }

    fn present_custom_message(
        &self,
        ctx: &MessagePresentationContext<'_>,
        next: &dyn Fn() -> Option<Presentation>,
    ) -> Option<Presentation> {
        let Some(cfg) = self.effective_config() else {
            return next();
        };
        let show_icons = cfg.icons && ctx.preferences.icon_set != PresentationIconSet::Ascii;
        if let Some(label) = notice_label(ctx.custom_type, ctx.entry) {
            let raw_text = notice_text(ctx.entry, ctx.fallback);
            if label.has_text() || !raw_text.trim().is_empty() {
                let border_color = label
                    .tone
                    .map(|tone| StyleColor::semantic(tone.semantic_color()))
                    .unwrap_or_else(|| {
                        message_border_color(&cfg.message_border_colors, MessageColorKind::Custom)
                    });
                let mut title_spans = Vec::new();
                if show_icons {
                    title_spans.push(ViewSpan::styled(
                        tool_kind_icon("subagent"),
                        ViewStyle::fg(border_color.clone()),
                    ));
                }
                if let Some(name) = &label.name {
                    if !title_spans.is_empty() {
                        title_spans.push(ViewSpan::raw(" "));
                    }
                    title_spans.push(ViewSpan::styled(
                        name.clone(),
                        ViewStyle::semantic(SemanticColor::Text),
                    ));
                }
                if let Some(status) = &label.status {
                    if !title_spans.is_empty() {
                        title_spans.push(ViewSpan::raw(" "));
                    }
                    title_spans.push(ViewSpan::styled(
                        status.clone(),
                        ViewStyle::fg(border_color.clone()),
                    ));
                }
                let body_text = notice_body_text(ctx.custom_type, ctx.entry, ctx.fallback, &label);
                let trimmed_body = body_text.trim();
                let body = if trimmed_body.is_empty() {
                    Vec::new()
                } else {
                    vec![ViewBlock::Markdown {
                        text: trimmed_body.to_string(),
                        max_lines: (!ctx.expanded).then_some(1),
                    }]
                };
                let frame = match cfg.style {
                    TidyStyle::Frame => FrameStyle::Bordered {
                        title: label.name.clone(),
                        color: border_color,
                    },
                    TidyStyle::Rail => FrameStyle::Rail {
                        color: border_color,
                    },
                };
                return Some(Presentation {
                    frame,
                    icon: None,
                    header: ViewLine::new(title_spans),
                    body,
                    footer: None,
                    collapsible: true,
                });
            }
        }

        let mut doc = next()?;
        let color = message_border_color(&cfg.message_border_colors, MessageColorKind::Custom);
        let glyph = if ctx.custom_type.starts_with("subagent") {
            tool_kind_icon("subagent")
        } else {
            message_icon(MessageIconKind::Custom)
        };
        let title = if show_icons {
            format!("{glyph} [{}]", ctx.custom_type)
        } else {
            format!("[{}]", ctx.custom_type)
        };
        doc.frame = match cfg.style {
            TidyStyle::Frame => FrameStyle::Bordered {
                title: Some(title),
                color,
            },
            TidyStyle::Rail => FrameStyle::Rail { color },
        };
        Some(doc)
    }
}

fn status_icon_for_tool(ctx: &ToolPresentationContext<'_>, ascii: bool) -> StatusIcon {
    if ctx.is_partial() {
        StatusIcon::spinner(ViewStyle::slot("tidy.icon.running", SemanticColor::Accent))
    } else if ctx.is_error {
        StatusIcon::symbol(
            if ascii { "x" } else { "✗" },
            ViewStyle::slot("tidy.icon.error", SemanticColor::Error),
        )
    } else {
        StatusIcon::symbol(
            if ascii { "+" } else { "✓" },
            ViewStyle::slot("tidy.icon.success", SemanticColor::Success),
        )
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
        let mins = secs / 60;
        let rem = secs % 60;
        Some(format!("{mins}m{rem:02}s"))
    }
}

fn duration_badge(ctx: &ToolPresentationContext<'_>) -> Option<String> {
    let formatted = format_compact_duration(ctx.duration_ms?)?;
    if ctx.is_partial() {
        Some(format!("running {formatted}"))
    } else {
        Some(formatted)
    }
}

fn tool_path_arg<'a>(ctx: &'a ToolPresentationContext<'a>) -> Option<&'a str> {
    ctx.args
        .get("file_path")
        .or_else(|| ctx.args.get("filePath"))
        .or_else(|| ctx.args.get("path"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn build_tool_title(
    ctx: &ToolPresentationContext<'_>,
    config: &TidyConfig,
    border_color: &StyleColor,
    icons: bool,
    ascii: bool,
) -> (String, ViewLine, Option<String>) {
    let sep = if ascii { " | " } else { " · " };
    let mut spans = Vec::new();
    let mut plain = String::new();
    let mut copy_text = None;

    if is_path_arg_tool(ctx.tool_name)
        && let Some(raw_path) = tool_path_arg(ctx)
    {
        let display_path = shorten_display_path(raw_path, ctx.cwd);
        copy_text = Some(raw_path.to_string());
        if icons {
            spans.push(ViewSpan::styled(
                format!("{} ", tool_kind_icon(ctx.tool_name)),
                ViewStyle::fg(border_color.clone()),
            ));
            if let Some(entry) = file_icon(raw_path) {
                spans.push(ViewSpan::styled(
                    format!("{} ", entry.icon),
                    ViewStyle::fg(StyleColor::rgb(entry.rgb.0, entry.rgb.1, entry.rgb.2)),
                ));
            }
        }
        spans.push(ViewSpan::styled(
            ctx.tool_name.to_string(),
            ViewStyle::fg(border_color.clone()),
        ));
        spans.push(ViewSpan::raw(" "));
        spans.push(ViewSpan::styled(
            display_path.clone(),
            ViewStyle::semantic(SemanticColor::Text),
        ));
        plain.push_str(ctx.tool_name);
        plain.push(' ');
        plain.push_str(&display_path);
    } else {
        if icons {
            spans.push(ViewSpan::styled(
                format!("{} ", tool_kind_icon(ctx.tool_name)),
                ViewStyle::fg(border_color.clone()),
            ));
        }
        spans.push(ViewSpan::styled(
            ctx.tool_name.to_string(),
            ViewStyle::fg(border_color.clone()),
        ));
        plain.push_str(ctx.tool_name);
    }

    if config.show_duration
        && let Some(badge) = duration_badge(ctx)
    {
        spans.push(ViewSpan::styled(
            format!("{sep}{badge}"),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
        plain.push_str(sep);
        plain.push_str(&badge);
    } else if ctx.is_partial() {
        spans.push(ViewSpan::styled(
            format!("{sep}running"),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
        plain.push_str(sep);
        plain.push_str("running");
    }

    (plain, ViewLine::new(spans), copy_text)
}

fn fallback_tool_presentation(ctx: &ToolPresentationContext<'_>) -> Presentation {
    let mut header_spans = vec![ViewSpan::styled(
        ctx.tool_name.to_string(),
        ViewStyle::slot("tool.title", SemanticColor::ToolTitle).bold(),
    )];
    if let Some(summary) = compact_args_summary(ctx.args, ctx.fallback_detail) {
        header_spans.push(ViewSpan::raw(" "));
        header_spans.push(ViewSpan::styled(
            summary,
            ViewStyle::semantic(SemanticColor::Muted),
        ));
    }

    let mut body = Vec::new();
    let text = extract_text(ctx);
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        let style = if ctx.is_error {
            ViewStyle::semantic(SemanticColor::Error)
        } else {
            ViewStyle::semantic(SemanticColor::ToolOutput)
        };
        body.push(ViewBlock::Paragraph {
            text: trimmed.to_string(),
            style,
            max_lines: (!ctx.expanded && !ctx.is_error).then_some(5),
            tail: false,
        });
    } else if ctx.is_error
        && let Some(err) = ctx.error_message.filter(|s| !s.trim().is_empty())
    {
        body.push(ViewBlock::Paragraph {
            text: err.trim().to_string(),
            style: ViewStyle::semantic(SemanticColor::Error),
            max_lines: None,
            tail: false,
        });
    }

    Presentation {
        frame: FrameStyle::Plain,
        icon: None,
        header: ViewLine::new(header_spans),
        body,
        footer: None,
        collapsible: true,
    }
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

fn truncate_chars(input: &str, max_chars: usize) -> String {
    let mut chars = input.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn apply_shell_enhancements(
    doc: &mut Presentation,
    ctx: &ToolPresentationContext<'_>,
    config: &TidyConfig,
    ascii: bool,
) {
    // Tighten collapsed non-error result output budget (matches pi-tidy `bashResultLines`, incl. 0).
    if !ctx.expanded && !ctx.is_error {
        if config.bash_result_lines == 0 {
            let mut hidden_output = 0usize;
            doc.body.retain(|block| {
                if let ViewBlock::Paragraph {
                    text, tail: true, ..
                } = block
                {
                    hidden_output += text.lines().count().max(1);
                    false
                } else {
                    true
                }
            });
            if hidden_output > 0 {
                let ell = if ascii { "..." } else { "…" };
                doc.body
                    .push(ViewBlock::Line(ViewLine::new(vec![ViewSpan::styled(
                        format!(
                            "{ell} ({hidden_output} line{}, {} to expand)",
                            if hidden_output == 1 { "" } else { "s" },
                            ctx.expand_hint
                        ),
                        ViewStyle::semantic(SemanticColor::Dim),
                    )])));
            }
        } else {
            for block in &mut doc.body {
                if let ViewBlock::Paragraph {
                    max_lines: Some(limit),
                    tail: true,
                    ..
                } = block
                {
                    *limit = (*limit).min(config.bash_result_lines);
                }
            }
        }
    }

    // Remove redundant "Took X" / "Elapsed X" line when top border already displays duration.
    if config.show_duration && ctx.duration_ms.is_some() {
        remove_trailing_duration_line(&mut doc.body);
    }

    // Syntax-highlight the shell command with our custom TS-aligned shell tokenizer.
    if config.highlight_bash
        && let Some(command) = ctx
            .args
            .get("command")
            .and_then(Value::as_str)
            .map(|s| s.replace('\r', ""))
            .filter(|s| !s.trim().is_empty())
    {
        let prompt = if ctx.tool_name == "powershell" {
            "PS> "
        } else {
            "$ "
        };
        let timeout_suffix = ctx
            .args
            .get("timeout")
            .and_then(Value::as_u64)
            .map(|t| format!(" (timeout {t}s)"));

        if ctx.expanded {
            let mut lines = highlight_bash_lines(&command);
            let first = if lines.is_empty() {
                Vec::new()
            } else {
                lines.remove(0)
            };
            let mut header_spans = vec![ViewSpan::styled(
                prompt.to_string(),
                ViewStyle::slot("tool.shell.prompt", SemanticColor::ToolTitle).bold(),
            )];
            header_spans.extend(first);
            if let Some(timeout) = timeout_suffix {
                header_spans.push(ViewSpan::styled(
                    timeout,
                    ViewStyle::semantic(SemanticColor::Muted),
                ));
            }
            doc.header = ViewLine::new(header_spans);
            for (idx, line_spans) in lines.into_iter().enumerate() {
                doc.body
                    .insert(idx, ViewBlock::Line(ViewLine::new(line_spans)));
            }
        } else {
            let collapsed = collapse_bash_command(&command, COLLAPSED_COMMAND_CHARS);
            let mut header_spans = vec![ViewSpan::styled(
                prompt.to_string(),
                ViewStyle::slot("tool.shell.prompt", SemanticColor::ToolTitle).bold(),
            )];
            header_spans.extend(highlight_bash_spans(&collapsed.head));
            if collapsed.hidden_lines > 0 || collapsed.truncated_chars {
                let mut parts = Vec::new();
                if collapsed.hidden_lines > 0 {
                    parts.push(format!("+{} more lines", collapsed.hidden_lines));
                }
                if collapsed.truncated_chars {
                    parts.push("truncated".to_string());
                }
                header_spans.push(ViewSpan::styled(
                    format!(" ({}, {})", parts.join(", "), ctx.expand_hint),
                    ViewStyle::semantic(SemanticColor::Muted),
                ));
            }
            if let Some(timeout) = timeout_suffix {
                header_spans.push(ViewSpan::styled(
                    timeout,
                    ViewStyle::semantic(SemanticColor::Muted),
                ));
            }
            doc.header = ViewLine::new(header_spans);
        }
    }
}

fn remove_trailing_duration_line(body: &mut Vec<ViewBlock>) {
    let is_duration_line = |block: &ViewBlock| match block {
        ViewBlock::Line(line) if line.spans.len() == 1 => {
            let text = line.spans[0].text.as_str();
            text.starts_with("Took ") || text.starts_with("Elapsed ")
        }
        _ => false,
    };
    if let Some(pos) = body.iter().rposition(is_duration_line) {
        body.remove(pos);
        if pos > 0
            && matches!(body.get(pos - 1), Some(ViewBlock::Line(line)) if line.spans.is_empty())
        {
            body.remove(pos - 1);
        }
    }
}

fn apply_write_enhancements(
    doc: &mut Presentation,
    ctx: &ToolPresentationContext<'_>,
    config: &TidyConfig,
) {
    let path = tool_path_arg(ctx)
        .or(ctx.fallback_detail)
        .unwrap_or_default();
    let content = ctx
        .args
        .get("content")
        .and_then(Value::as_str)
        .map(|s| s.replace('\r', ""))
        .unwrap_or_default();
    let limit = config.write_lines;
    let max_lines = (!ctx.expanded).then_some(limit);

    if !ctx.expanded && limit == 0 {
        let total = content.lines().count();
        doc.body
            .retain(|block| !matches!(block, ViewBlock::Code { .. }));
        if total > 0 {
            doc.body
                .push(ViewBlock::Line(ViewLine::new(vec![ViewSpan::styled(
                    format!("... ({total} lines hidden, {} to expand)", ctx.expand_hint),
                    ViewStyle::semantic(SemanticColor::Dim),
                )])));
        }
        return;
    }

    if !content.trim().is_empty() {
        if config.render_markdown && is_markdown_path(path) {
            if let Some(pos) = doc
                .body
                .iter()
                .position(|b| matches!(b, ViewBlock::Code { .. }))
            {
                doc.body[pos] = ViewBlock::Markdown {
                    text: content,
                    max_lines,
                };
                return;
            }
        } else if config.render_latex
            && is_latex_path(path)
            && let Some(pos) = doc
                .body
                .iter()
                .position(|b| matches!(b, ViewBlock::Code { .. }))
        {
            doc.body[pos] = ViewBlock::Code {
                code: content,
                language: Some("latex".to_string()),
                start_line: None,
                max_lines,
            };
            return;
        }
    }

    if ctx.expanded {
        return;
    }
    for block in &mut doc.body {
        if let ViewBlock::Code {
            code, max_lines, ..
        } = block
        {
            let current_lines = code.split('\n').count();
            if current_lines > limit {
                *max_lines = Some(limit);
            }
        }
    }
}

fn apply_read_enhancements(
    doc: &mut Presentation,
    ctx: &ToolPresentationContext<'_>,
    config: &TidyConfig,
) {
    if !ctx.expanded || ctx.is_error {
        return;
    }
    let path = tool_path_arg(ctx)
        .or(ctx.fallback_detail)
        .unwrap_or_default();
    let is_md = config.render_markdown && is_markdown_path(path);
    let is_tex = config.render_latex && is_latex_path(path);
    if !is_md && !is_tex {
        return;
    }
    let text = extract_text(ctx);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    // Preserve trailing truncation/continuation notices emitted by Pi's read tool.
    let (body_text, notice) = split_read_continuation(trimmed);
    if let Some(pos) = doc
        .body
        .iter()
        .position(|block| matches!(block, ViewBlock::Code { .. } | ViewBlock::Paragraph { .. }))
    {
        doc.body[pos] = if is_md {
            ViewBlock::Markdown {
                text: body_text.to_string(),
                max_lines: None,
            }
        } else {
            ViewBlock::Code {
                code: body_text.to_string(),
                language: Some("latex".to_string()),
                start_line: None,
                max_lines: None,
            }
        };
        if let Some(notice_text) = notice {
            doc.body.insert(
                pos + 1,
                ViewBlock::Line(ViewLine::new(vec![ViewSpan::styled(
                    notice_text.to_string(),
                    ViewStyle::semantic(SemanticColor::Warning),
                )])),
            );
        }
    }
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

fn apply_edit_enhancements(
    doc: &mut Presentation,
    ctx: &ToolPresentationContext<'_>,
    config: &TidyConfig,
) {
    let file_path = tool_path_arg(ctx).map(str::to_string);
    for block in &mut doc.body {
        if let ViewBlock::Diff {
            diff,
            file_path: block_path,
            max_lines,
            context_lines,
            split,
            split_min_width,
            show_expand_hint,
            ..
        } = block
        {
            if config.diff_context < 4 {
                *diff = trim_diff_context(diff, config.diff_context);
            }
            if block_path.is_none() {
                *block_path = file_path.clone();
            }
            *max_lines = (!ctx.expanded).then_some(config.diff_lines);
            *context_lines = Some(config.diff_context);
            *split = Some(config.split_diff);
            *split_min_width = Some(config.split_diff_min_width);
            *show_expand_hint = Some(!ctx.expanded);
        }
    }
}

fn file_extension(path: &str) -> &str {
    let name = path.rsplit(['/', '\\']).next().unwrap_or("");
    name.rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map_or("", |(_, ext)| ext)
}

pub fn is_markdown_path(path: &str) -> bool {
    matches!(
        file_extension(path).to_ascii_lowercase().as_str(),
        "md" | "markdown" | "mdx" | "rmd"
    )
}

pub fn is_latex_path(path: &str) -> bool {
    matches!(
        file_extension(path).to_ascii_lowercase().as_str(),
        "tex" | "latex" | "ltx" | "sty" | "cls" | "bib"
    )
}

fn extract_text(ctx: &ToolPresentationContext<'_>) -> String {
    if let Some(res) = ctx.render_result
        && let Some(blocks) = res.get("content").and_then(Value::as_array)
    {
        let mut texts = Vec::new();
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("text")
                && let Some(text) = block.get("text").and_then(Value::as_str)
            {
                texts.push(text.replace('\r', ""));
            }
        }
        return texts.join("\n");
    }
    ctx.fallback_output
        .map(|s| s.replace('\r', ""))
        .unwrap_or_default()
}

/// Strips outer tidy box-drawing borders (`╭─…─╮`, `╰─…─╯`, leading `│ `, trailing ` │`) from
/// selected screen text so pasting code or command output stays clean.
///
/// Selections without tidy frame markers are returned untouched.
pub fn clean_copy_text(text: &str) -> String {
    crate::clean_copy::clean_copy_text(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_plugin::{EmptyActivityLookup, PresentationPreferences, StyleColor};
    use serde_json::json;

    fn make_ctx<'a>(
        call_id: &'a pi_core::ToolCallId,
        tool_name: &'a str,
        args: &'a Value,
        render_result: Option<&'a Value>,
        is_error: bool,
        expanded: bool,
        duration_ms: Option<f64>,
    ) -> ToolPresentationContext<'a> {
        ToolPresentationContext {
            tool_call_id: call_id,
            tool_name,
            args,
            fallback_detail: None,
            fallback_output: None,
            render_result,
            preview: None,
            is_pending: false,
            is_running: false,
            is_error,
            error_message: None,
            duration_ms,
            cwd: "/workspace",
            expanded,
            expand_hint: "Ctrl+O",
            width: 80,
            activities: &EmptyActivityLookup,
            preferences: PresentationPreferences::default(),
        }
    }

    #[test]
    fn wraps_base_tool_with_status_aware_border_path_title_and_copy_chip() {
        let presenter = TidyToolPresenter::new(TidyConfig::default());
        let call_id = pi_core::ToolCallId::new("call_1");
        let args = json!({"path": "/workspace/src/lib.rs"});
        let ctx = make_ctx(&call_id, "read", &args, None, false, false, Some(42.0));
        let doc = presenter
            .present_tool(&ctx, &|| {
                Some(Presentation {
                    frame: FrameStyle::Boxed {
                        bg: Some(StyleColor::semantic(SemanticColor::ToolSuccessBg)),
                    },
                    icon: None,
                    header: ViewLine::new(vec![ViewSpan::raw("read src/lib.rs")]),
                    body: Vec::new(),
                    footer: None,
                    collapsible: true,
                })
            })
            .unwrap();

        assert!(matches!(
            &doc.frame,
            FrameStyle::Rail { color } if *color == StyleColor::semantic(SemanticColor::ToolTitle)
        ));
        assert!(matches!(doc.icon, Some(StatusIcon::Symbol { glyph, .. }) if glyph == "✓"));

        let err_ctx = make_ctx(&call_id, "read", &args, None, true, false, None);
        let err_doc = presenter.present_tool(&err_ctx, &|| None).unwrap();
        assert!(matches!(
            &err_doc.frame,
            FrameStyle::Rail { color } if *color == StyleColor::semantic(SemanticColor::Error)
        ));
        assert!(matches!(err_doc.icon, Some(StatusIcon::Symbol { glyph, .. }) if glyph == "✗"));
    }

    #[test]
    fn bash_tool_uses_custom_highlighter_and_honors_zero_result_lines() {
        let presenter = TidyToolPresenter::new(TidyConfig {
            style: TidyStyle::Frame,
            bash_result_lines: 0,
            ..TidyConfig::default()
        });
        let call_id = pi_core::ToolCallId::new("call_2");
        let args = json!({"command": "cargo test --workspace\necho done"});
        let ctx = make_ctx(&call_id, "bash", &args, None, false, false, Some(1_250.0));
        let doc = presenter
            .present_tool(&ctx, &|| {
                Some(Presentation {
                    frame: FrameStyle::Boxed { bg: None },
                    icon: None,
                    header: ViewLine::new(vec![ViewSpan::raw("$ cargo test")]),
                    body: vec![
                        ViewBlock::Paragraph {
                            text: "line1\nline2\nline3\nline4".to_string(),
                            style: ViewStyle::semantic(SemanticColor::ToolOutput),
                            max_lines: Some(5),
                            tail: true,
                        },
                        ViewBlock::Line(ViewLine::default()),
                        ViewBlock::Line(ViewLine::new(vec![ViewSpan::raw("Took 1.3s")])),
                    ],
                    footer: None,
                    collapsible: true,
                })
            })
            .unwrap();

        assert!(matches!(
            &doc.frame,
            FrameStyle::Bordered { color, .. }
                if *color == StyleColor::semantic(SemanticColor::BashMode)
        ));
        // Header carries custom highlighted bash spans + collapsed multiline hint.
        assert!(doc.header.spans.iter().any(|s| s.text == "cargo"
            && s.style.fg == Some(StyleColor::semantic(SemanticColor::SyntaxFunction))));
        assert!(
            doc.header
                .spans
                .iter()
                .any(|s| s.text.contains("+1 more lines"))
        );
        // Zero bash_result_lines replaces output paragraph with compact hidden-lines notice.
        assert!(
            !doc.body
                .iter()
                .any(|b| matches!(b, ViewBlock::Paragraph { .. }))
        );
    }

    #[test]
    fn expanded_markdown_and_latex_read_and_write_previews_work() {
        let presenter = TidyToolPresenter::new(TidyConfig::default());
        let call_id = pi_core::ToolCallId::new("call_3");
        let args = json!({"file_path": "docs/paper.tex"});
        let result =
            json!({"content": [{"type": "text", "text": "\\section{Intro}\n$a^2 + b^2 = c^2$"}]});
        let ctx = make_ctx(&call_id, "read", &args, Some(&result), false, true, None);
        let doc = presenter
            .present_tool(&ctx, &|| {
                Some(Presentation {
                    frame: FrameStyle::Boxed { bg: None },
                    icon: None,
                    header: ViewLine::new(vec![ViewSpan::raw("read docs/paper.tex")]),
                    body: vec![ViewBlock::Code {
                        code: "\\section{Intro}".to_string(),
                        language: Some("tex".to_string()),
                        start_line: Some(1),
                        max_lines: None,
                    }],
                    footer: None,
                    collapsible: true,
                })
            })
            .unwrap();

        assert!(matches!(
            &doc.body[0],
            ViewBlock::Code {
                language: Some(lang),
                max_lines: None,
                ..
            } if lang == "latex"
        ));
    }

    #[test]
    fn edit_tool_populates_split_diff_options_and_trims_context() {
        let presenter = TidyToolPresenter::new(TidyConfig {
            diff_context: 1,
            diff_lines: 12,
            split_diff: true,
            split_diff_min_width: 80,
            ..TidyConfig::default()
        });
        let call_id = pi_core::ToolCallId::new("call_4");
        let args = json!({"path": "src/main.rs"});
        let ctx = make_ctx(&call_id, "edit", &args, None, false, false, None);
        let doc = presenter
            .present_tool(&ctx, &|| {
                Some(Presentation {
                    frame: FrameStyle::Boxed { bg: None },
                    icon: None,
                    header: ViewLine::new(vec![ViewSpan::raw("edit src/main.rs")]),
                    body: vec![ViewBlock::Diff {
                        diff: " 1 a\n 2 b\n 3 c\n-4 old\n+4 new\n 5 d\n 6 e".to_string(),
                        first_changed_line: None,
                        file_path: None,
                        max_lines: None,
                        context_lines: None,
                        split: None,
                        split_min_width: None,
                        show_expand_hint: None,
                    }],
                    footer: None,
                    collapsible: true,
                })
            })
            .unwrap();

        assert!(matches!(
            &doc.body[0],
            ViewBlock::Diff {
                diff,
                file_path: Some(fp),
                max_lines: Some(12),
                context_lines: Some(1),
                split: Some(true),
                split_min_width: Some(80),
                show_expand_hint: Some(true),
                ..
            } if fp == "src/main.rs" && diff.contains("...") && !diff.contains(" 1 a")
        ));
    }

    #[test]
    fn clean_copy_strips_box_borders_and_leaves_plain_text_untouched() {
        let framed = "╭─ bash · 0.2s ──────╮\n│ $ echo hi          │\n│ hi                 │\n╰────────────────────╯";
        assert_eq!(clean_copy_text(framed), "$ echo hi\nhi");

        let plain = "fn main() {\n    println!(\"hello\");\n}";
        assert_eq!(clean_copy_text(plain), plain);
    }
}
