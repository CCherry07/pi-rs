//! Declarative `Presentation` IR middleware and box-border copy cleaner for `pi-plugin-tidy`.

use pi_plugin::{
    FrameStyle, MessagePresentationContext, MessagePresenter, Presentation, PresentationIconSet,
    SemanticColor, StatusIcon, StyleColor, ToolPresentationContext, ToolPresenter, ViewBlock,
    ViewLine, ViewSpan, ViewStyle,
};
use serde_json::Value;

use crate::config::{TidyConfig, TidyStyle};

/// Outer middleware wrapping built-in, MCP, and third-party tool presentations in tidy
/// transparent rounded or rail frames with status-aware border slots, bash syntax highlighting,
/// tighter collapsed preview budgets, and markdown read previews.
#[derive(Debug, Clone)]
pub struct TidyToolPresenter {
    config: TidyConfig,
}

impl TidyToolPresenter {
    pub fn new(config: TidyConfig) -> Self {
        Self { config }
    }
}

impl ToolPresenter for TidyToolPresenter {
    fn matches_tool(&self, _tool_name: &str) -> bool {
        true
    }

    fn subscribes_to_activities(&self, _tool_name: &str) -> bool {
        // Static tools stay zero-redraw; tools like `spawn_agent` retain their own subscription.
        false
    }

    fn present_tool(
        &self,
        ctx: &ToolPresentationContext<'_>,
        next: &dyn Fn() -> Option<Presentation>,
    ) -> Option<Presentation> {
        let mut doc = next().unwrap_or_else(|| fallback_tool_presentation(ctx));
        let ascii = ctx.preferences.icon_set == PresentationIconSet::Ascii;

        if self.config.icons && doc.icon.is_none() {
            doc.icon = Some(status_icon_for_tool(ctx, ascii));
        }

        match ctx.tool_name {
            "bash" | "powershell" => apply_shell_enhancements(&mut doc, ctx, &self.config),
            "write" => apply_write_enhancements(&mut doc, ctx, &self.config),
            "read" => apply_read_enhancements(&mut doc, ctx, &self.config),
            _ => {}
        }

        let border_color = border_color_for_tool(ctx);
        let title = tool_frame_title(ctx, &self.config);
        doc.frame = match self.config.style {
            TidyStyle::Rounded => FrameStyle::Bordered {
                title: Some(title),
                color: border_color,
            },
            TidyStyle::Rail => {
                if self.config.show_duration
                    && let Some(badge) = duration_badge(ctx)
                {
                    append_duration_span(&mut doc.header, &badge, ascii);
                }
                FrameStyle::Rail {
                    color: border_color,
                }
            }
        };

        Some(doc)
    }
}

/// Outer middleware applying transparent rounded/rail frames to custom message presentations.
#[derive(Debug, Clone)]
pub struct TidyMessagePresenter {
    config: TidyConfig,
}

impl TidyMessagePresenter {
    pub fn new(config: TidyConfig) -> Self {
        Self { config }
    }
}

impl MessagePresenter for TidyMessagePresenter {
    fn matches_custom_type(&self, _custom_type: &str) -> bool {
        self.config.frame_messages
    }

    fn present_custom_message(
        &self,
        ctx: &MessagePresentationContext<'_>,
        next: &dyn Fn() -> Option<Presentation>,
    ) -> Option<Presentation> {
        if !self.config.frame_messages {
            return next();
        }
        let mut doc = next()?;
        let color = StyleColor::slot("tidy.border.message", SemanticColor::BorderMuted);
        doc.frame = match self.config.style {
            TidyStyle::Rounded => FrameStyle::Bordered {
                title: Some(ctx.custom_type.to_string()),
                color,
            },
            TidyStyle::Rail => FrameStyle::Rail { color },
        };
        Some(doc)
    }
}

fn border_color_for_tool(ctx: &ToolPresentationContext<'_>) -> StyleColor {
    if ctx.is_partial() {
        StyleColor::slot("tidy.border.running", SemanticColor::BorderAccent)
    } else if ctx.is_error {
        StyleColor::slot("tidy.border.error", SemanticColor::Error)
    } else {
        StyleColor::slot("tidy.border.success", SemanticColor::BorderMuted)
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

fn tool_frame_title(ctx: &ToolPresentationContext<'_>, config: &TidyConfig) -> String {
    let sep = if ctx.preferences.icon_set == PresentationIconSet::Ascii {
        " | "
    } else {
        " · "
    };
    if config.show_duration
        && let Some(badge) = duration_badge(ctx)
    {
        return format!("{}{sep}{badge}", ctx.tool_name);
    }
    if ctx.is_partial() {
        return format!("{}{sep}running", ctx.tool_name);
    }
    ctx.tool_name.to_string()
}

fn append_duration_span(header: &mut ViewLine, badge: &str, ascii: bool) {
    let sep = if ascii { " | " } else { " · " };
    header.push(ViewSpan::styled(
        format!("{sep}{badge}"),
        ViewStyle::semantic(SemanticColor::Dim),
    ));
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
) {
    // Tighten collapsed non-error result output budget (matches pi-tidy `bashResultLines`).
    if !ctx.expanded && !ctx.is_error {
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

    // Remove redundant "Took X" / "Elapsed X" line when rounded title already displays duration.
    if config.show_duration && config.style == TidyStyle::Rounded && ctx.duration_ms.is_some() {
        remove_trailing_duration_line(&mut doc.body);
    }

    // Syntax-highlight the shell command using a `ViewBlock::Code` block (zero-ANSI, syntect-backed).
    if config.highlight_bash
        && let Some(command) = ctx
            .args
            .get("command")
            .and_then(Value::as_str)
            .map(|s| s.replace('\r', ""))
            .filter(|s| !s.trim().is_empty())
    {
        let lang = if ctx.tool_name == "powershell" {
            "powershell"
        } else {
            "bash"
        };
        let prompt = if ctx.tool_name == "powershell" {
            "PS>"
        } else {
            "$"
        };
        let lines: Vec<&str> = command.split('\n').collect();
        let timeout_suffix = ctx
            .args
            .get("timeout")
            .and_then(Value::as_u64)
            .map(|t| format!(" (timeout {t}s)"));

        let mut header_spans = vec![ViewSpan::styled(
            prompt.to_string(),
            ViewStyle::slot("tool.shell.prompt", SemanticColor::ToolTitle).bold(),
        )];
        if !ctx.expanded && lines.len() > 1 {
            header_spans.push(ViewSpan::styled(
                format!(" (+{} lines)", lines.len() - 1),
                ViewStyle::semantic(SemanticColor::Dim),
            ));
        }
        if let Some(timeout) = timeout_suffix {
            header_spans.push(ViewSpan::styled(
                timeout,
                ViewStyle::semantic(SemanticColor::Muted),
            ));
        }
        doc.header = ViewLine::new(header_spans);

        let code_block = ViewBlock::Code {
            code: if ctx.expanded {
                command
            } else {
                lines.first().copied().unwrap_or_default().to_string()
            },
            language: Some(lang.to_string()),
            start_line: None,
            max_lines: (!ctx.expanded).then_some(1),
        };
        // Strip leading blank separator if the inner presenter inserted one before output, then
        // insert the syntax-highlighted command at the top of the body.
        doc.body.insert(0, code_block);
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
    if ctx.expanded {
        return;
    }
    let limit = config.write_preview_lines;
    for block in &mut doc.body {
        if let ViewBlock::Code {
            code, max_lines, ..
        } = block
        {
            let current_lines: Vec<&str> = code.split('\n').collect();
            if current_lines.len() > limit {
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
    if !config.render_markdown_read || !ctx.expanded || ctx.is_error {
        return;
    }
    let path = ctx
        .args
        .get("file_path")
        .or_else(|| ctx.args.get("path"))
        .and_then(Value::as_str)
        .or(ctx.fallback_detail)
        .unwrap_or_default();
    if !is_markdown_path(path) {
        return;
    }
    let text = extract_text(ctx);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    // Replace the primary code/paragraph preview block with rendered Markdown while preserving
    // any trailing truncation notice or image blocks.
    if let Some(pos) = doc
        .body
        .iter()
        .position(|block| matches!(block, ViewBlock::Code { .. } | ViewBlock::Paragraph { .. }))
    {
        doc.body[pos] = ViewBlock::Markdown {
            text: trimmed.to_string(),
            max_lines: None,
        };
    }
}

fn is_markdown_path(path: &str) -> bool {
    let lower = path.trim().to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown") || lower.ends_with(".mdx")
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
    let lines: Vec<&str> = text.split('\n').collect();
    let has_tidy_border = lines.iter().any(|line| {
        let trimmed = line.trim();
        is_horizontal_border(trimmed)
            || (trimmed.starts_with('│') && trimmed.ends_with('│') && trimmed.chars().count() >= 2)
    });
    if !has_tidy_border {
        return text.to_string();
    }

    let mut cleaned = Vec::with_capacity(lines.len());
    for line in lines {
        let trimmed = line.trim();
        if is_horizontal_border(trimmed) {
            continue;
        }
        if let Some(inner) = strip_vertical_frame(line) {
            cleaned.push(inner.trim_end().to_string());
        } else {
            cleaned.push(line.to_string());
        }
    }
    cleaned.join("\n")
}

fn is_horizontal_border(trimmed: &str) -> bool {
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let Some(last) = chars.next_back() else {
        return false;
    };
    matches!((first, last), ('╭', '╮') | ('╰', '╯'))
        && trimmed.chars().filter(|&ch| ch == '─').count() >= 2
}

fn strip_vertical_frame(line: &str) -> Option<&str> {
    let trimmed_start = line.trim_start();
    let after_left = trimmed_start
        .strip_prefix("│ ")
        .or_else(|| trimmed_start.strip_prefix('│'))?;
    let trimmed_end = after_left.trim_end();
    if let Some(body) = trimmed_end
        .strip_suffix(" │")
        .or_else(|| trimmed_end.strip_suffix('│'))
    {
        Some(body)
    } else {
        // Left-rail or right-clipped bordered line: still strip leading rail.
        Some(after_left)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_plugin::{EmptyActivityLookup, PresentationPreferences};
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
    fn wraps_base_tool_with_status_aware_rounded_border_and_duration_title() {
        let presenter = TidyToolPresenter::new(TidyConfig::default());
        let call_id = pi_core::ToolCallId::new("call_1");
        let args = json!({"path": "src/lib.rs"});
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

        assert_eq!(
            doc.frame,
            FrameStyle::Bordered {
                title: Some("read · 42ms".to_string()),
                color: StyleColor::slot("tidy.border.success", SemanticColor::BorderMuted),
            }
        );
        assert!(matches!(doc.icon, Some(StatusIcon::Symbol { glyph, .. }) if glyph == "✓"));

        let err_ctx = make_ctx(&call_id, "read", &args, None, true, false, None);
        let err_doc = presenter.present_tool(&err_ctx, &|| None).unwrap();
        assert_eq!(
            err_doc.frame,
            FrameStyle::Bordered {
                title: Some("read".to_string()),
                color: StyleColor::slot("tidy.border.error", SemanticColor::Error),
            }
        );
        assert!(matches!(err_doc.icon, Some(StatusIcon::Symbol { glyph, .. }) if glyph == "✗"));
    }

    #[test]
    fn bash_tool_gets_syntax_highlighted_code_block_and_tighter_preview_budget() {
        let presenter = TidyToolPresenter::new(TidyConfig {
            bash_result_lines: 2,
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

        assert_eq!(
            doc.frame,
            FrameStyle::Bordered {
                title: Some("bash · 1.2s".to_string()),
                color: StyleColor::slot("tidy.border.success", SemanticColor::BorderMuted),
            }
        );
        assert!(matches!(
            &doc.body[0],
            ViewBlock::Code {
                language: Some(lang),
                max_lines: Some(1),
                ..
            } if lang == "bash"
        ));
        assert!(matches!(
            &doc.body[1],
            ViewBlock::Paragraph {
                max_lines: Some(2),
                tail: true,
                ..
            }
        ));
        assert_eq!(doc.body.len(), 2, "duplicate Took line should be stripped");
    }

    #[test]
    fn expanded_markdown_read_switches_body_to_markdown_block() {
        let presenter = TidyToolPresenter::new(TidyConfig::default());
        let call_id = pi_core::ToolCallId::new("call_3");
        let args = json!({"file_path": "docs/README.md"});
        let result = json!({"content": [{"type": "text", "text": "# Heading\n\nBody text"}]});
        let ctx = make_ctx(&call_id, "read", &args, Some(&result), false, true, None);
        let doc = presenter
            .present_tool(&ctx, &|| {
                Some(Presentation {
                    frame: FrameStyle::Boxed { bg: None },
                    icon: None,
                    header: ViewLine::new(vec![ViewSpan::raw("read docs/README.md")]),
                    body: vec![ViewBlock::Code {
                        code: "# Heading\n\nBody text".to_string(),
                        language: Some("md".to_string()),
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
            ViewBlock::Markdown { text, max_lines: None } if text.contains("# Heading")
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
