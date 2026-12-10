//! Frontend-agnostic [`Presentation`] IR presenter for `schedule`.

use pi_plugin::{
    FrameStyle, Presentation, PresentationDensity, PresentationIconSet, SemanticColor, StatusIcon,
    StyleColor, ToolPresentationContext, ToolPresenter, TreeNode, ViewBlock, ViewLine, ViewSpan,
    ViewStyle,
};
use serde_json::Value;

/// First-party [`ToolPresenter`] for persistent scheduled tasks (`schedule`).
pub struct SchedulePresenter;

impl ToolPresenter for SchedulePresenter {
    fn matches_tool(&self, tool_name: &str) -> bool {
        tool_name == "schedule"
    }

    fn present_tool(
        &self,
        ctx: &ToolPresentationContext<'_>,
        _next: &dyn Fn() -> Option<Presentation>,
    ) -> Option<Presentation> {
        let ascii = ctx.preferences.icon_set == PresentationIconSet::Ascii;
        let compact = ctx.preferences.density == PresentationDensity::Compact;
        let sep = if ascii { " | " } else { " · " };

        let action = ctx
            .args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("list");
        let scope = ctx.args.get("scope").and_then(Value::as_str);
        let arg_name = ctx.args.get("name").and_then(Value::as_str);
        let arg_job_id = ctx.args.get("job_id").and_then(Value::as_str);
        let arg_schedule = ctx.args.get("schedule").and_then(Value::as_str);

        let mut header_spans = vec![
            ViewSpan::styled("schedule", ViewStyle::semantic(SemanticColor::Muted)),
            ViewSpan::styled(sep, ViewStyle::semantic(SemanticColor::Dim)),
            ViewSpan::styled(
                action,
                ViewStyle::slot("schedule.action", SemanticColor::Accent).bold(),
            ),
        ];
        if let Some(name) = arg_name.filter(|s| !s.trim().is_empty()) {
            header_spans.push(ViewSpan::styled(
                format!("{sep}{}", name.trim()),
                ViewStyle::semantic(SemanticColor::Text).bold(),
            ));
        } else if let Some(job_id) = arg_job_id.filter(|s| !s.trim().is_empty()) {
            header_spans.push(ViewSpan::styled(
                format!("{sep}{}", short_id(job_id)),
                ViewStyle::semantic(SemanticColor::Text),
            ));
        }
        if let Some(expr) = arg_schedule.filter(|s| !s.trim().is_empty()) {
            header_spans.push(ViewSpan::styled(
                format!("{sep}{expr}"),
                ViewStyle::semantic(SemanticColor::Dim),
            ));
        }
        if let Some(scope) = scope.filter(|s| *s == "project") {
            header_spans.push(ViewSpan::styled(
                format!("{sep}{scope}"),
                ViewStyle::semantic(SemanticColor::Dim),
            ));
        }

        let rail_color = if ctx.is_error {
            StyleColor::slot("schedule.rail.error", SemanticColor::Error)
        } else {
            StyleColor::slot("schedule.rail", SemanticColor::BorderAccent)
        };
        let icon = if ctx.is_partial() {
            StatusIcon::spinner(ViewStyle::semantic(SemanticColor::Accent))
        } else if ctx.is_error {
            StatusIcon::symbol(
                if ascii { "x" } else { "✗" },
                ViewStyle::semantic(SemanticColor::Error),
            )
        } else {
            StatusIcon::symbol(
                if ascii { "T" } else { "⏱" },
                ViewStyle::slot("schedule.action", SemanticColor::Accent),
            )
        };

        let mut body = Vec::new();
        if ctx.is_error {
            let err = extract_error(ctx);
            if !err.is_empty() {
                body.push(ViewBlock::Tree {
                    nodes: vec![TreeNode::leaf(
                        None,
                        ViewLine::new(vec![ViewSpan::styled(
                            err.lines().next().unwrap_or(&err).to_string(),
                            ViewStyle::semantic(SemanticColor::Error),
                        )]),
                    )],
                });
            }
            return Some(Presentation {
                frame: FrameStyle::Rail { color: rail_color },
                icon: Some(icon),
                header: ViewLine::new(header_spans),
                body,
                footer: None,
                collapsible: true,
            });
        }

        let details = ctx.details();
        match action {
            "create" | "follow_up" => {
                let mut entries = Vec::new();
                if let Some(expr) = arg_schedule {
                    entries.push(("schedule".to_string(), expr.to_string()));
                }
                if let Some(tz) = ctx
                    .args
                    .get("timezone")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    entries.push(("timezone".to_string(), tz.to_string()));
                }
                if let Some(job) = details {
                    if let Some(id) = job.get("id").and_then(Value::as_str) {
                        entries.push((
                            "job".to_string(),
                            if ctx.expanded {
                                id.to_string()
                            } else {
                                short_id(id).to_string()
                            },
                        ));
                    }
                    if let Some(enabled) = job.get("enabled").and_then(Value::as_bool) {
                        entries.push((
                            "status".to_string(),
                            if enabled { "enabled" } else { "paused" }.to_string(),
                        ));
                    }
                    if let Some(depth) = job
                        .get("chain_depth")
                        .and_then(Value::as_u64)
                        .filter(|d| *d > 0)
                    {
                        entries.push(("chain_depth".to_string(), depth.to_string()));
                    }
                }
                if !entries.is_empty() {
                    body.push(ViewBlock::KeyValues { entries });
                }
                if let Some(prompt) = ctx
                    .args
                    .get("prompt")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                {
                    body.push(ViewBlock::Paragraph {
                        text: prompt.to_string(),
                        style: ViewStyle::semantic(SemanticColor::Muted),
                        max_lines: (!ctx.expanded).then_some(if compact { 1 } else { 2 }),
                        tail: false,
                    });
                }
            }
            "list" => {
                let jobs = details
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                header_spans.push(ViewSpan::styled(
                    format!("{sep}{} total", jobs.len()),
                    ViewStyle::semantic(SemanticColor::Dim),
                ));
                let nodes = if jobs.is_empty() {
                    vec![TreeNode::leaf(
                        None,
                        ViewLine::new(vec![ViewSpan::styled(
                            "No scheduled tasks",
                            ViewStyle::semantic(SemanticColor::Dim),
                        )]),
                    )]
                } else {
                    let limit = if ctx.expanded {
                        jobs.len()
                    } else if compact {
                        4
                    } else {
                        8
                    };
                    let mut nodes: Vec<TreeNode> = jobs
                        .iter()
                        .take(limit)
                        .map(|job| job_tree_node(job, ascii, sep, ctx.expanded))
                        .collect();
                    if jobs.len() > limit {
                        let ellipsis = if ascii { "..." } else { "…" };
                        nodes.push(TreeNode::leaf(
                            None,
                            ViewLine::new(vec![ViewSpan::styled(
                                format!(
                                    "{ellipsis} {} more tasks ({} to expand)",
                                    jobs.len() - limit,
                                    ctx.expand_hint
                                ),
                                ViewStyle::semantic(SemanticColor::Dim),
                            )]),
                        ));
                    }
                    nodes
                };
                body.push(ViewBlock::Tree { nodes });
            }
            "history" => {
                let runs = details
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                header_spans.push(ViewSpan::styled(
                    format!("{sep}{} runs", runs.len()),
                    ViewStyle::semantic(SemanticColor::Dim),
                ));
                let nodes = if runs.is_empty() {
                    vec![TreeNode::leaf(
                        None,
                        ViewLine::new(vec![ViewSpan::styled(
                            "No execution history",
                            ViewStyle::semantic(SemanticColor::Dim),
                        )]),
                    )]
                } else {
                    let limit = if ctx.expanded {
                        runs.len()
                    } else if compact {
                        3
                    } else {
                        6
                    };
                    let mut nodes: Vec<TreeNode> = runs
                        .iter()
                        .take(limit)
                        .map(|run| run_tree_node(run, ascii, sep, ctx.expanded))
                        .collect();
                    if runs.len() > limit {
                        let ellipsis = if ascii { "..." } else { "…" };
                        nodes.push(TreeNode::leaf(
                            None,
                            ViewLine::new(vec![ViewSpan::styled(
                                format!(
                                    "{ellipsis} {} more runs ({} to expand)",
                                    runs.len() - limit,
                                    ctx.expand_hint
                                ),
                                ViewStyle::semantic(SemanticColor::Dim),
                            )]),
                        ));
                    }
                    nodes
                };
                body.push(ViewBlock::Tree { nodes });
            }
            _ => {
                if let Some(job) = details.filter(|v| v.is_object()) {
                    body.push(ViewBlock::Tree {
                        nodes: vec![job_tree_node(job, ascii, sep, ctx.expanded)],
                    });
                }
            }
        }

        Some(Presentation {
            frame: FrameStyle::Rail { color: rail_color },
            icon: Some(icon),
            header: ViewLine::new(header_spans),
            body,
            footer: None,
            collapsible: true,
        })
    }
}

fn job_tree_node(job: &Value, ascii: bool, sep: &str, expanded: bool) -> TreeNode {
    let name = job
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("job")
        .to_string();
    let enabled = job.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let runs = job.get("runs").and_then(Value::as_u64).unwrap_or(0);
    let id = job.get("id").and_then(Value::as_str).unwrap_or("");

    let icon = if enabled {
        StatusIcon::symbol(
            if ascii { "+" } else { "✓" },
            ViewStyle::semantic(SemanticColor::Success),
        )
    } else {
        StatusIcon::symbol(
            if ascii { "o" } else { "○" },
            ViewStyle::semantic(SemanticColor::Muted),
        )
    };
    let mut label = ViewLine::new(vec![
        ViewSpan::styled(name, ViewStyle::semantic(SemanticColor::Text).bold()),
        ViewSpan::styled(
            format!("{sep}{}", if enabled { "enabled" } else { "paused" }),
            ViewStyle::semantic(if enabled {
                SemanticColor::Success
            } else {
                SemanticColor::Muted
            }),
        ),
    ]);
    if runs > 0 {
        label.push(ViewSpan::styled(
            format!("{sep}{runs} runs"),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }
    if expanded && !id.is_empty() {
        label.push(ViewSpan::styled(
            format!("{sep}{id}"),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }
    let mut node = TreeNode::leaf(Some(icon), label);
    if expanded
        && let Some(prompt) = job
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        node = node.with_body(vec![ViewBlock::Paragraph {
            text: prompt.to_string(),
            style: ViewStyle::semantic(SemanticColor::Muted),
            max_lines: None,
            tail: false,
        }]);
    }
    node
}

fn run_tree_node(run: &Value, ascii: bool, sep: &str, expanded: bool) -> TreeNode {
    let status = run
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let job_id = run.get("job_id").and_then(Value::as_str).unwrap_or("");
    let (icon, style) = match status {
        "completed" => (
            StatusIcon::symbol(
                if ascii { "+" } else { "✓" },
                ViewStyle::semantic(SemanticColor::Success),
            ),
            ViewStyle::semantic(SemanticColor::Success),
        ),
        "running" => (
            StatusIcon::spinner(ViewStyle::semantic(SemanticColor::Accent)),
            ViewStyle::semantic(SemanticColor::Accent),
        ),
        "failed" => (
            StatusIcon::symbol(
                if ascii { "x" } else { "✗" },
                ViewStyle::semantic(SemanticColor::Error),
            ),
            ViewStyle::semantic(SemanticColor::Error),
        ),
        "aborted" | "timed_out" => (
            StatusIcon::symbol(
                if ascii { "!" } else { "⊘" },
                ViewStyle::semantic(SemanticColor::Warning),
            ),
            ViewStyle::semantic(SemanticColor::Warning),
        ),
        _ => (
            StatusIcon::symbol(
                if ascii { "?" } else { "○" },
                ViewStyle::semantic(SemanticColor::Muted),
            ),
            ViewStyle::semantic(SemanticColor::Muted),
        ),
    };
    let mut label = ViewLine::new(vec![ViewSpan::styled(status, style)]);
    if !job_id.is_empty() {
        label.push(ViewSpan::styled(
            format!("{sep}{}", if expanded { job_id } else { short_id(job_id) }),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }
    let mut node = TreeNode::leaf(Some(icon), label);
    let summary = run
        .get("error")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(|err| (err.trim(), SemanticColor::Error))
        .or_else(|| {
            run.get("output")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(|out| (out.trim(), SemanticColor::Muted))
        });
    if let Some((text, color)) = summary {
        node = node.with_body(vec![ViewBlock::Paragraph {
            text: text.to_string(),
            style: ViewStyle::semantic(color),
            max_lines: (!expanded).then_some(1),
            tail: false,
        }]);
    }
    node
}

fn extract_error(ctx: &ToolPresentationContext<'_>) -> String {
    if let Some(res) = ctx.render_result
        && let Some(blocks) = res.get("content").and_then(Value::as_array)
    {
        let joined: Vec<&str> = blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect();
        if !joined.is_empty() {
            return joined.join("\n").trim().to_string();
        }
    }
    ctx.fallback_output
        .or(ctx.error_message)
        .map(str::trim)
        .unwrap_or_default()
        .to_string()
}

fn short_id(id: &str) -> &str {
    let trimmed = id.trim();
    if trimmed.len() > 8 {
        &trimmed[..8]
    } else {
        trimmed
    }
}
