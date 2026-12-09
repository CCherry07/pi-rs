//! Frontend-agnostic [`Presentation`] IR presenter for `codemode`.

use pi_plugin::{
    FrameStyle, Presentation, PresentationDensity, PresentationIconSet, SemanticColor, StatusIcon,
    StyleColor, ToolPresentationContext, ToolPresenter, TreeNode, ViewBlock, ViewLine, ViewSpan,
    ViewStyle,
};
use serde_json::Value;

use crate::CODEMODE_TOOL_NAME;

/// First-party [`ToolPresenter`] for `codemode` JavaScript tool-composition calls.
pub struct CodemodePresenter;

impl ToolPresenter for CodemodePresenter {
    fn matches_tool(&self, tool_name: &str) -> bool {
        tool_name == CODEMODE_TOOL_NAME
    }

    fn present_tool(
        &self,
        ctx: &ToolPresentationContext<'_>,
        _next: &dyn Fn() -> Option<Presentation>,
    ) -> Option<Presentation> {
        let ascii = ctx.preferences.icon_set == PresentationIconSet::Ascii;
        let sep = if ascii { " | " } else { " · " };
        let compact = ctx.preferences.density == PresentationDensity::Compact;

        let calls = ctx
            .details()
            .and_then(|d| d.get("calls"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let running_calls = calls
            .iter()
            .filter(|call| call.get("status").and_then(Value::as_str) == Some("running"))
            .count();

        let mut header_spans = vec![ViewSpan::styled(
            CODEMODE_TOOL_NAME,
            ViewStyle::slot("codemode.title", SemanticColor::ToolTitle).bold(),
        )];
        if !calls.is_empty() {
            let word = if calls.len() == 1 { "call" } else { "calls" };
            header_spans.push(ViewSpan::styled(
                format!("{sep}{} {word}", calls.len()),
                ViewStyle::slot("codemode.meta", SemanticColor::Muted),
            ));
            if running_calls > 0 {
                header_spans.push(ViewSpan::styled(
                    format!(" ({running_calls} running)"),
                    ViewStyle::semantic(SemanticColor::Accent),
                ));
            }
        } else if ctx.is_partial() {
            header_spans.push(ViewSpan::styled(
                format!("{sep}running"),
                ViewStyle::semantic(SemanticColor::Accent),
            ));
        }
        if let Some(ms) = ctx.duration_ms.filter(|ms| *ms >= 100.0) {
            header_spans.push(ViewSpan::styled(
                format!("{sep}{}", format_duration(ms)),
                ViewStyle::semantic(SemanticColor::Dim),
            ));
        }

        let mut body = Vec::new();
        if let Some(code) = ctx
            .args
            .get("code")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|code| !code.is_empty())
        {
            let lines: Vec<&str> = code.split('\n').collect();
            let code_limit = if ctx.expanded {
                lines.len()
            } else if compact {
                2
            } else {
                3
            };
            let shown = lines
                .iter()
                .take(code_limit)
                .copied()
                .collect::<Vec<_>>()
                .join("\n");
            body.push(ViewBlock::Line(ViewLine::default()));
            body.push(ViewBlock::Code {
                code: shown,
                language: Some("js".to_string()),
                start_line: None,
                max_lines: None,
            });
            if lines.len() > code_limit {
                body.push(ViewBlock::Line(ViewLine::new(vec![ViewSpan::styled(
                    format!(
                        "... ({} more source lines, {} to expand)",
                        lines.len() - code_limit,
                        ctx.expand_hint
                    ),
                    ViewStyle::semantic(SemanticColor::Dim),
                )])));
            }
        }

        if !calls.is_empty() {
            let call_limit = if ctx.expanded {
                calls.len()
            } else if compact {
                3
            } else {
                5
            };
            let start = calls.len().saturating_sub(call_limit);
            let mut nodes = Vec::new();
            if start > 0 {
                let ellipsis = if ascii { "..." } else { "…" };
                nodes.push(TreeNode::leaf(
                    None,
                    ViewLine::new(vec![ViewSpan::styled(
                        format!("{ellipsis} {start} earlier nested calls"),
                        ViewStyle::semantic(SemanticColor::Dim),
                    )]),
                ));
            }
            for call in &calls[start..] {
                nodes.push(nested_call_node(call, ascii, ctx.expanded));
            }
            body.push(ViewBlock::Line(ViewLine::default()));
            body.push(ViewBlock::Tree { nodes });
        }

        let output = extract_text(ctx);
        let trimmed = output.trim();
        if !trimmed.is_empty() {
            let output_lines: Vec<&str> = trimmed.split('\n').collect();
            let limit = if ctx.expanded {
                output_lines.len()
            } else if compact {
                3
            } else {
                6
            };
            let shown = output_lines
                .iter()
                .take(limit)
                .copied()
                .collect::<Vec<_>>()
                .join("\n");
            body.push(ViewBlock::Line(ViewLine::default()));
            body.push(ViewBlock::Paragraph {
                text: shown,
                style: ViewStyle::semantic(if ctx.is_error {
                    SemanticColor::Error
                } else {
                    SemanticColor::ToolOutput
                }),
                max_lines: None,
                tail: false,
            });
            if output_lines.len() > limit {
                body.push(ViewBlock::Line(ViewLine::new(vec![
                    ViewSpan::styled(
                        format!("... ({} more lines, ", output_lines.len() - limit),
                        ViewStyle::semantic(SemanticColor::Muted),
                    ),
                    ViewSpan::styled(ctx.expand_hint, ViewStyle::semantic(SemanticColor::Dim)),
                    ViewSpan::styled(" to expand)", ViewStyle::semantic(SemanticColor::Muted)),
                ])));
            }
        } else if ctx.is_error
            && let Some(err) = ctx.error_message.filter(|s| !s.trim().is_empty())
        {
            body.push(ViewBlock::Line(ViewLine::default()));
            body.push(ViewBlock::Paragraph {
                text: err.trim().to_string(),
                style: ViewStyle::semantic(SemanticColor::Error),
                max_lines: None,
                tail: false,
            });
        }

        if let Some(full_path) = ctx
            .details()
            .and_then(|d| d.get("fullOutputPath"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            body.push(ViewBlock::Line(ViewLine::default()));
            body.push(ViewBlock::Line(ViewLine::new(vec![ViewSpan::styled(
                format!("[Full output: {full_path}]"),
                ViewStyle::semantic(SemanticColor::Warning),
            )])));
        }

        push_result_images(&mut body, ctx.render_result);

        let bg = if ctx.is_partial() {
            SemanticColor::ToolPendingBg
        } else if ctx.is_error {
            SemanticColor::ToolErrorBg
        } else {
            SemanticColor::ToolSuccessBg
        };
        Some(Presentation {
            frame: FrameStyle::Boxed {
                bg: Some(StyleColor::semantic(bg)),
            },
            icon: None,
            header: ViewLine::new(header_spans),
            body,
            footer: None,
            collapsible: true,
        })
    }
}

fn nested_call_node(call: &Value, ascii: bool, expanded: bool) -> TreeNode {
    let name = call
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_string();
    let status = call
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    let has_error = call
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|e| !e.trim().is_empty());

    let (icon, name_style) = match status {
        "running" => (
            StatusIcon::spinner(ViewStyle::semantic(SemanticColor::Accent)),
            ViewStyle::semantic(SemanticColor::Text).bold(),
        ),
        "cancelled" => (
            StatusIcon::symbol(
                if ascii { "!" } else { "⊘" },
                ViewStyle::semantic(SemanticColor::Warning),
            ),
            ViewStyle::semantic(SemanticColor::Warning),
        ),
        "failed" | "error" => (
            StatusIcon::symbol(
                if ascii { "x" } else { "✗" },
                ViewStyle::semantic(SemanticColor::Error),
            ),
            ViewStyle::semantic(SemanticColor::Error),
        ),
        _ if has_error => (
            StatusIcon::symbol(
                if ascii { "x" } else { "✗" },
                ViewStyle::semantic(SemanticColor::Error),
            ),
            ViewStyle::semantic(SemanticColor::Error),
        ),
        _ => (
            StatusIcon::symbol(
                if ascii { "+" } else { "✓" },
                ViewStyle::semantic(SemanticColor::Success),
            ),
            ViewStyle::semantic(SemanticColor::Muted),
        ),
    };

    let mut label = ViewLine::new(vec![ViewSpan::styled(name, name_style)]);
    if let Some(ms) = call
        .get("durationMs")
        .and_then(Value::as_f64)
        .filter(|ms| *ms >= 50.0)
    {
        label.push(ViewSpan::styled(
            format!(" ({})", format_duration(ms)),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }
    let mut node = TreeNode::leaf(Some(icon), label);
    if let Some(err) = call
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        let preview = if expanded {
            err.to_string()
        } else {
            err.lines().next().unwrap_or(err).to_string()
        };
        node = node.with_body(vec![ViewBlock::Paragraph {
            text: preview,
            style: ViewStyle::semantic(SemanticColor::Error),
            max_lines: (!expanded).then_some(1),
            tail: false,
        }]);
    }
    node
}

fn extract_text(ctx: &ToolPresentationContext<'_>) -> String {
    if let Some(res) = ctx.render_result
        && let Some(blocks) = res.get("content").and_then(Value::as_array)
    {
        let texts: Vec<&str> = blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect();
        if !texts.is_empty() {
            return texts.join("\n").replace('\r', "");
        }
    }
    ctx.fallback_output
        .map(|s| s.replace('\r', ""))
        .unwrap_or_default()
}

fn push_result_images(body: &mut Vec<ViewBlock>, render_result: Option<&Value>) {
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

fn format_duration(ms: f64) -> String {
    if ms < 1_000.0 {
        format!("{}ms", ms.round() as u64)
    } else {
        format!("{:.1}s", (ms / 1_000.0).max(0.0))
    }
}
