//! Frontend-agnostic [`Presentation`] IR presenter for Hermes memory and skill management tools.

use pi_plugin::{
    FrameStyle, Presentation, PresentationDensity, PresentationIconSet, SemanticColor, StatusIcon,
    StyleColor, ToolPresentationContext, ToolPresenter, TreeNode, ViewBlock, ViewLine, ViewSpan,
    ViewStyle,
};
use serde_json::Value;

/// First-party [`ToolPresenter`] covering all six Hermes memory/skill tools:
/// `memory`, `memory_search`, `session_search`, `skill_view`, `skills_list`, and `skill_manage`.
pub struct HermesMemoryPresenter;

impl ToolPresenter for HermesMemoryPresenter {
    fn matches_tool(&self, tool_name: &str) -> bool {
        matches!(
            tool_name,
            "memory"
                | "memory_search"
                | "session_search"
                | "skill_view"
                | "skills_list"
                | "skill_manage"
        )
    }

    fn present_tool(
        &self,
        ctx: &ToolPresentationContext<'_>,
        _next: &dyn Fn() -> Option<Presentation>,
    ) -> Option<Presentation> {
        match ctx.tool_name {
            "memory" => Some(present_memory(ctx)),
            "memory_search" => Some(present_memory_search(ctx)),
            "session_search" => Some(present_session_search(ctx)),
            "skill_view" => Some(present_skill_view(ctx)),
            "skills_list" => Some(present_skills_list(ctx)),
            "skill_manage" => Some(present_skill_manage(ctx)),
            _ => None,
        }
    }
}

fn rail_color(ctx: &ToolPresentationContext<'_>) -> StyleColor {
    if ctx.is_error {
        StyleColor::slot("memory.rail.error", SemanticColor::Error)
    } else if ctx.is_partial() {
        StyleColor::slot("memory.rail.active", SemanticColor::BorderAccent)
    } else {
        StyleColor::slot("memory.rail", SemanticColor::BorderMuted)
    }
}

fn status_icon(
    ctx: &ToolPresentationContext<'_>,
    default_unicode: &'static str,
    default_ascii: &'static str,
) -> StatusIcon {
    let ascii = ctx.preferences.icon_set == PresentationIconSet::Ascii;
    if ctx.is_partial() {
        StatusIcon::spinner(ViewStyle::semantic(SemanticColor::Accent))
    } else if ctx.is_error {
        StatusIcon::symbol(
            if ascii { "x" } else { "✗" },
            ViewStyle::semantic(SemanticColor::Error),
        )
    } else {
        StatusIcon::symbol(
            if ascii {
                default_ascii
            } else {
                default_unicode
            },
            ViewStyle::slot("memory.accent", SemanticColor::Accent),
        )
    }
}

fn sep(ctx: &ToolPresentationContext<'_>) -> &'static str {
    if ctx.preferences.icon_set == PresentationIconSet::Ascii {
        " | "
    } else {
        " · "
    }
}

fn preview_limit(ctx: &ToolPresentationContext<'_>, comfortable: usize, compact: usize) -> usize {
    match ctx.preferences.density {
        PresentationDensity::Comfortable => comfortable,
        PresentationDensity::Compact => compact,
    }
}

fn present_memory(ctx: &ToolPresentationContext<'_>) -> Presentation {
    let sep = sep(ctx);
    let target = ctx
        .args
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("memory");
    let ops = ctx.args.get("operations").and_then(Value::as_array);
    let action_label = if let Some(ops) = ops.filter(|ops| !ops.is_empty()) {
        format!("batch ({} ops)", ops.len())
    } else {
        ctx.args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("update")
            .to_string()
    };

    let mut header = ViewLine::new(vec![
        ViewSpan::styled("memory", ViewStyle::semantic(SemanticColor::Muted)),
        ViewSpan::styled(sep, ViewStyle::semantic(SemanticColor::Dim)),
        ViewSpan::styled(
            action_label,
            ViewStyle::slot("memory.accent", SemanticColor::Accent).bold(),
        ),
        ViewSpan::styled(
            format!("{sep}{target}"),
            ViewStyle::semantic(SemanticColor::Dim),
        ),
    ]);
    if ctx
        .details()
        .and_then(|d| d.get("staged"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        header.push(ViewSpan::styled(
            format!("{sep}staged"),
            ViewStyle::semantic(SemanticColor::Warning).bold(),
        ));
    }
    if let Some(usage) = ctx
        .details()
        .and_then(|d| d.get("usage"))
        .and_then(Value::as_str)
    {
        header.push(ViewSpan::styled(
            format!("{sep}{usage}"),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }

    let mut body = Vec::new();
    if ctx.is_error {
        let msg = ctx
            .details()
            .and_then(|d| d.get("message").or_else(|| d.get("error")))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| extract_error(ctx));
        if !msg.trim().is_empty() {
            body.push(ViewBlock::Paragraph {
                text: msg.trim().to_string(),
                style: ViewStyle::semantic(SemanticColor::Error),
                max_lines: (!ctx.expanded).then_some(2),
                tail: false,
            });
        }
        if ctx.expanded
            && let Some(guidance) = ctx
                .details()
                .and_then(|d| d.get("guidance"))
                .and_then(Value::as_str)
        {
            body.push(ViewBlock::Paragraph {
                text: guidance.trim().to_string(),
                style: ViewStyle::semantic(SemanticColor::Warning),
                max_lines: None,
                tail: false,
            });
        }
    } else {
        let content_preview = ctx
            .args
            .get("content")
            .or_else(|| ctx.args.get("new_text"))
            .or_else(|| ctx.args.get("old_text"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(content) = content_preview {
            body.push(ViewBlock::Paragraph {
                text: content.to_string(),
                style: ViewStyle::semantic(if ctx.expanded {
                    SemanticColor::Text
                } else {
                    SemanticColor::Muted
                }),
                max_lines: (!ctx.expanded).then_some(preview_limit(ctx, 2, 1)),
                tail: false,
            });
        } else if let Some(msg) = ctx
            .details()
            .and_then(|d| d.get("message").or_else(|| d.get("_change")))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            body.push(ViewBlock::Tree {
                nodes: vec![TreeNode::leaf(
                    None,
                    ViewLine::new(vec![ViewSpan::styled(
                        msg.trim().to_string(),
                        ViewStyle::semantic(SemanticColor::Dim),
                    )]),
                )],
            });
        }
    }

    Presentation {
        frame: FrameStyle::Rail {
            color: rail_color(ctx),
        },
        icon: Some(status_icon(ctx, "◈", "*")),
        header,
        body,
        footer: None,
        collapsible: true,
    }
}

fn present_memory_search(ctx: &ToolPresentationContext<'_>) -> Presentation {
    let sep = sep(ctx);
    let query = ctx
        .args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let mut header = ViewLine::new(vec![
        ViewSpan::styled("memory search", ViewStyle::semantic(SemanticColor::Muted)),
        ViewSpan::styled(sep, ViewStyle::semantic(SemanticColor::Dim)),
        ViewSpan::styled(
            format!("\"{query}\""),
            ViewStyle::slot("memory.accent", SemanticColor::Accent).bold(),
        ),
    ]);
    if let Some(target) = ctx.args.get("target").and_then(Value::as_str) {
        header.push(ViewSpan::styled(
            format!("{sep}target:{target}"),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }
    if let Some(category) = ctx.args.get("category").and_then(Value::as_str) {
        header.push(ViewSpan::styled(
            format!("{sep}category:{category}"),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }
    if let Some(count) = ctx
        .details()
        .and_then(|d| d.get("count"))
        .and_then(Value::as_u64)
    {
        let word = if count == 1 { "hit" } else { "hits" };
        header.push(ViewSpan::styled(
            format!("{sep}{count} {word}"),
            ViewStyle::semantic(SemanticColor::Muted),
        ));
    }

    let body = search_result_body(ctx, preview_limit(ctx, 6, 3));
    Presentation {
        frame: FrameStyle::Rail {
            color: rail_color(ctx),
        },
        icon: Some(status_icon(ctx, "⌕", "?")),
        header,
        body,
        footer: None,
        collapsible: true,
    }
}

fn present_session_search(ctx: &ToolPresentationContext<'_>) -> Presentation {
    let sep = sep(ctx);
    let session_id = ctx
        .args
        .get("session_id")
        .or_else(|| ctx.args.get("sessionId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let around_message_id = ctx
        .args
        .get("around_message_id")
        .or_else(|| ctx.args.get("aroundMessageId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let query_summary = if let (Some(session), Some(anchor)) = (session_id, around_message_id) {
        format!(
            "scroll {}@{}",
            truncate_chars(session, 16),
            truncate_chars(anchor, 16)
        )
    } else if let Some(session) = session_id {
        format!("read {}", truncate_chars(session, 24))
    } else if let Some(q) = ctx
        .args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        format!("\"{q}\"")
    } else if let Some(line) = ctx
        .args
        .get("markdown")
        .and_then(Value::as_str)
        .and_then(|md| md.lines().find(|l| !l.trim().is_empty()))
    {
        truncate_chars(line.trim(), 56)
    } else {
        "browse".to_string()
    };

    let mut header = ViewLine::new(vec![
        ViewSpan::styled("session search", ViewStyle::semantic(SemanticColor::Muted)),
        ViewSpan::styled(sep, ViewStyle::semantic(SemanticColor::Dim)),
        ViewSpan::styled(
            query_summary,
            ViewStyle::slot("memory.accent", SemanticColor::Accent).bold(),
        ),
    ]);
    if let Some(role) = ctx
        .args
        .get("role_filter")
        .or_else(|| ctx.args.get("roleFilter"))
        .or_else(|| ctx.args.get("role"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        header.push(ViewSpan::styled(
            format!("{sep}role:{role}"),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }
    if let Some(source) = ctx
        .args
        .get("source")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        header.push(ViewSpan::styled(
            format!("{sep}source:{source}"),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }
    if let Some(project) = ctx.args.get("project").and_then(Value::as_str) {
        header.push(ViewSpan::styled(
            format!("{sep}{project}"),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }

    let body = search_result_body(ctx, preview_limit(ctx, 6, 3));
    Presentation {
        frame: FrameStyle::Rail {
            color: rail_color(ctx),
        },
        icon: Some(status_icon(ctx, "⌕", "?")),
        header,
        body,
        footer: None,
        collapsible: true,
    }
}

fn present_skills_list(ctx: &ToolPresentationContext<'_>) -> Presentation {
    let sep = sep(ctx);
    let header = ViewLine::new(vec![
        ViewSpan::styled("skills", ViewStyle::semantic(SemanticColor::Muted)),
        ViewSpan::styled(sep, ViewStyle::semantic(SemanticColor::Dim)),
        ViewSpan::styled(
            "list",
            ViewStyle::slot("memory.accent", SemanticColor::Accent).bold(),
        ),
    ]);
    let body = search_result_body(ctx, preview_limit(ctx, 8, 4));
    Presentation {
        frame: FrameStyle::Rail {
            color: rail_color(ctx),
        },
        icon: Some(status_icon(ctx, "◈", "*")),
        header,
        body,
        footer: None,
        collapsible: true,
    }
}

fn present_skill_view(ctx: &ToolPresentationContext<'_>) -> Presentation {
    let sep = sep(ctx);
    let target = ctx
        .args
        .get("skill_id")
        .or_else(|| ctx.args.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("skill");
    let mut header = ViewLine::new(vec![
        ViewSpan::styled("skill", ViewStyle::semantic(SemanticColor::Muted)),
        ViewSpan::styled(sep, ViewStyle::semantic(SemanticColor::Dim)),
        ViewSpan::styled(
            format!("view {target}"),
            ViewStyle::slot("memory.accent", SemanticColor::Accent).bold(),
        ),
    ]);
    if let Some(path) = ctx
        .args
        .get("file_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        header.push(ViewSpan::styled(
            format!("{sep}{path}"),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }

    let mut body = Vec::new();
    if ctx.is_error {
        let err = extract_error(ctx);
        if !err.is_empty() {
            body.push(ViewBlock::Paragraph {
                text: err,
                style: ViewStyle::semantic(SemanticColor::Error),
                max_lines: (!ctx.expanded).then_some(2),
                tail: false,
            });
        }
    } else if ctx.expanded {
        let text = extract_text(ctx);
        if !text.trim().is_empty() {
            body.push(ViewBlock::Markdown {
                text: text.trim().to_string(),
                max_lines: None,
            });
        }
    }

    let footer = (!ctx.is_error && !ctx.expanded).then(|| {
        ViewLine::new(vec![ViewSpan::styled(
            format!("({} to expand)", ctx.expand_hint),
            ViewStyle::semantic(SemanticColor::Dim),
        )])
    });

    Presentation {
        frame: FrameStyle::Rail {
            color: rail_color(ctx),
        },
        icon: Some(status_icon(ctx, "◈", "*")),
        header,
        body,
        footer,
        collapsible: true,
    }
}

fn present_skill_manage(ctx: &ToolPresentationContext<'_>) -> Presentation {
    let sep = sep(ctx);
    let action = ctx
        .args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("manage");
    let target = ctx
        .args
        .get("skill_id")
        .or_else(|| ctx.args.get("name"))
        .and_then(Value::as_str);

    let mut header = ViewLine::new(vec![
        ViewSpan::styled("skill", ViewStyle::semantic(SemanticColor::Muted)),
        ViewSpan::styled(sep, ViewStyle::semantic(SemanticColor::Dim)),
        ViewSpan::styled(
            action,
            ViewStyle::slot("memory.accent", SemanticColor::Accent).bold(),
        ),
    ]);
    if let Some(target) = target.filter(|s| !s.is_empty()) {
        header.push(ViewSpan::styled(
            format!(" {target}"),
            ViewStyle::semantic(SemanticColor::Text).bold(),
        ));
    }
    if let Some(scope) = ctx
        .args
        .get("scope")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        header.push(ViewSpan::styled(
            format!("{sep}{scope}"),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }
    if let Some(section) = ctx
        .args
        .get("section")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        header.push(ViewSpan::styled(
            format!("{sep}§{section}"),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }

    let body = search_result_body(ctx, preview_limit(ctx, 4, 2));
    Presentation {
        frame: FrameStyle::Rail {
            color: rail_color(ctx),
        },
        icon: Some(status_icon(ctx, "◈", "*")),
        header,
        body,
        footer: None,
        collapsible: true,
    }
}

fn search_result_body(
    ctx: &ToolPresentationContext<'_>,
    max_collapsed_lines: usize,
) -> Vec<ViewBlock> {
    let mut body = Vec::new();
    if ctx.is_error {
        let err = extract_error(ctx);
        if !err.is_empty() {
            body.push(ViewBlock::Paragraph {
                text: err,
                style: ViewStyle::semantic(SemanticColor::Error),
                max_lines: (!ctx.expanded).then_some(2),
                tail: false,
            });
        }
        return body;
    }
    let output = extract_text(ctx);
    let trimmed = output.trim();
    if !trimmed.is_empty() {
        body.push(ViewBlock::Paragraph {
            text: trimmed.to_string(),
            style: ViewStyle::semantic(SemanticColor::ToolOutput),
            max_lines: (!ctx.expanded).then_some(max_collapsed_lines),
            tail: false,
        });
    }
    body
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

fn extract_error(ctx: &ToolPresentationContext<'_>) -> String {
    let text = extract_text(ctx);
    if !text.trim().is_empty() {
        return text.trim().to_string();
    }
    ctx.error_message
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}
