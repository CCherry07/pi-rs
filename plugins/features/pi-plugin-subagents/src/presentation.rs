//! Frontend-agnostic [`Presentation`] IR presenters for subagent tools and custom messages.
//!
//! Zero terminal or Ratatui dependencies: emits pure semantic spans, recursive trees, Markdown
//! blocks, and theme-customizable [`StyleColor::Slot`] references that any frontend (TUI, RPC,
//! ACP, GUI) can render and any third-party presenter middleware can wrap or transform via `next()`.

use std::sync::Arc;

use pi_core::ToolCallId;
use pi_plugin::{
    ActivityId, ActivitySnapshot, ActivityStatus, FrameStyle, MessagePresentationContext,
    MessagePresenter, Presentation, PresentationDensity, PresentationIconSet,
    PresentationPreferences, SemanticColor, StatusIcon, StyleColor, ToolPresentationContext,
    ToolPresenter, TreeNode, ViewBlock, ViewLine, ViewSpan, ViewStyle,
};
use serde_json::Value;

use crate::runtime::{
    AgentLiveProgress, AgentState, AgentTaskReport, AgentView, LiveToolStep, LiveToolStepStatus,
    SubagentRuntime,
};

#[derive(Clone, Copy)]
struct SubagentGlyphs {
    sep: &'static str,
    arrow: &'static str,
    ellipsis: &'static str,
    queued: &'static str,
    done: &'static str,
    fail: &'static str,
    interrupted: &'static str,
    timed_out: &'static str,
    followup: &'static str,
    message: &'static str,
    list: &'static str,
    streaming: &'static str,
}

impl SubagentGlyphs {
    fn from_icon_set(icon_set: PresentationIconSet) -> Self {
        match icon_set {
            PresentationIconSet::Ascii => Self {
                sep: " | ",
                arrow: "->",
                ellipsis: "...",
                queued: "o",
                done: "+",
                fail: "x",
                interrupted: "!",
                timed_out: "T",
                followup: "->",
                message: "@",
                list: "*",
                streaming: "...",
            },
            PresentationIconSet::Unicode | PresentationIconSet::Nerd => Self {
                sep: " · ",
                arrow: "→",
                ellipsis: "…",
                queued: "○",
                done: "✓",
                fail: "✗",
                interrupted: "⊘",
                timed_out: "⏱",
                followup: "↳",
                message: "✉",
                list: "◈",
                streaming: "⋯",
            },
        }
    }
}

#[derive(Clone, Copy)]
struct SubagentLimits {
    task_lines: usize,
    running_steps: usize,
    report_lines: usize,
    multi_report_lines: usize,
    multi_message_lines: usize,
}

impl SubagentLimits {
    fn from_density(density: PresentationDensity) -> Self {
        match density {
            PresentationDensity::Compact => Self {
                task_lines: 1,
                running_steps: 2,
                report_lines: 5,
                multi_report_lines: 3,
                multi_message_lines: 2,
            },
            PresentationDensity::Comfortable => Self {
                task_lines: 2,
                running_steps: 3,
                report_lines: 10,
                multi_report_lines: 6,
                multi_message_lines: 4,
            },
        }
    }
}

pub(crate) struct SubagentPresenter {
    runtime: SubagentRuntime,
}

impl SubagentPresenter {
    pub(crate) fn new(runtime: SubagentRuntime) -> Self {
        Self { runtime }
    }
}

impl ToolPresenter for SubagentPresenter {
    fn matches_tool(&self, tool_name: &str) -> bool {
        matches!(
            tool_name,
            "spawn_agent"
                | "wait_agent"
                | "followup_task"
                | "send_message"
                | "interrupt_agent"
                | "list_agents"
        )
    }

    fn subscribes_to_activities(&self, _tool_name: &str) -> bool {
        true
    }

    fn present_tool(
        &self,
        ctx: &ToolPresentationContext<'_>,
        _next: &dyn Fn() -> Option<Presentation>,
    ) -> Option<Presentation> {
        match ctx.tool_name {
            "spawn_agent" => Some(self.present_spawn_agent(ctx)),
            "wait_agent" => Some(self.present_wait_agent(ctx)),
            "followup_task" => Some(self.present_followup(ctx)),
            "send_message" => Some(self.present_send_message(ctx)),
            "interrupt_agent" => Some(self.present_interrupt(ctx)),
            "list_agents" => Some(self.present_list_agents(ctx)),
            _ => None,
        }
    }
}

impl MessagePresenter for SubagentPresenter {
    fn matches_custom_type(&self, custom_type: &str) -> bool {
        matches!(custom_type, "agent_settled" | "agent_message")
    }

    fn is_collapsible(&self, custom_type: &str, _entry: &Value) -> bool {
        self.matches_custom_type(custom_type)
    }

    fn subscribes_to_activities(&self, _custom_type: &str) -> bool {
        true
    }

    fn present_custom_message(
        &self,
        ctx: &MessagePresentationContext<'_>,
        _next: &dyn Fn() -> Option<Presentation>,
    ) -> Option<Presentation> {
        let raw_body = extract_custom_body(ctx.entry, ctx.fallback, ctx.custom_type);
        match ctx.custom_type {
            "agent_settled" => Some(self.present_agent_settled(ctx, &raw_body)),
            "agent_message" => Some(self.present_agent_message(ctx, &raw_body)),
            _ => None,
        }
    }
}

impl SubagentPresenter {
    fn lookup_agent(
        &self,
        agent_id: Option<&str>,
        tool_call_id: Option<&ToolCallId>,
        activities: &dyn pi_plugin::ActivityLookup,
        profile_hint: &str,
        task_hint: &str,
    ) -> Option<AgentView> {
        if let Some(id) = agent_id
            && let Some(view) = self.runtime.view_agent(id)
        {
            return Some(view);
        }
        if let Some(call_id) = tool_call_id
            && let Some(view) = self.runtime.view_agent_by_tool_call(call_id)
        {
            return Some(view);
        }
        if !profile_hint.is_empty()
            && let Some(view) = self
                .runtime
                .find_unlinked_in_flight(profile_hint, task_hint)
        {
            return Some(view);
        }
        // Fallback to published ActivitySnapshot (covers standalone tests / remote RPC frontends).
        let activity = agent_id
            .and_then(|id| activities.get(&ActivityId::new(id)))
            .or_else(|| tool_call_id.and_then(|id| activities.by_tool_call(id)));
        activity.and_then(agent_view_from_activity)
    }

    fn resolve_target_role(
        &self,
        target: &str,
        activities: &dyn pi_plugin::ActivityLookup,
    ) -> String {
        if target == "parent" {
            return "parent".to_string();
        }
        if let Some(view) = self.runtime.view_agent(target)
            && !view.profile.is_empty()
        {
            return view.profile;
        }
        if let Some(activity) = activities.get(&ActivityId::new(target))
            && let Some(view) = agent_view_from_activity(activity)
            && !view.profile.is_empty()
        {
            return view.profile;
        }
        short_id(target).to_string()
    }

    fn present_spawn_agent(&self, ctx: &ToolPresentationContext<'_>) -> Presentation {
        let details = ctx.details();
        let arg_role = ctx.args.get("agent").and_then(Value::as_str).unwrap_or("");
        let arg_task = ctx.args.get("task").and_then(Value::as_str).unwrap_or("");
        let detached_arg = ctx
            .args
            .get("detached")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let fork_turns = ctx.args.get("fork_turns").and_then(Value::as_str);

        let details_agent_id = details
            .and_then(|d| d.get("agentId"))
            .and_then(Value::as_str);
        let tracked = self.lookup_agent(
            details_agent_id,
            Some(ctx.tool_call_id),
            ctx.activities,
            arg_role,
            arg_task,
        );

        let role = tracked
            .as_ref()
            .map(|v| v.profile.as_str())
            .filter(|r| !r.is_empty())
            .or_else(|| details.and_then(|d| d.get("agent")).and_then(Value::as_str))
            .filter(|r| !r.is_empty())
            .or((!arg_role.is_empty()).then_some(arg_role))
            .unwrap_or("agent");

        let task = (!arg_task.is_empty())
            .then_some(arg_task)
            .or_else(|| tracked.as_ref().and_then(|v| v.task.as_deref()))
            .unwrap_or("");

        let status = if ctx.is_error {
            ActivityStatus::Failed
        } else if let Some(view) = &tracked {
            view.effective_activity_status()
        } else if ctx.is_partial() {
            ActivityStatus::Starting
        } else if let Some(raw) = details.and_then(|d| d.get("state")).and_then(Value::as_str) {
            parse_activity_status(raw).unwrap_or(ActivityStatus::Running)
        } else {
            ActivityStatus::Completed
        };

        let has_report = tracked.as_ref().is_some_and(|v| v.last_report.is_some());
        let detached = tracked.as_ref().map_or(detached_arg, |v| v.detached);
        let step_count = tracked.as_ref().map_or(0, |v| v.live.step_count);
        let tokens = tracked.as_ref().map_or(0, AgentView::effective_tokens);
        let elapsed_secs = tracked.as_ref().and_then(AgentView::elapsed_seconds);

        let glyphs = SubagentGlyphs::from_icon_set(ctx.preferences.icon_set);
        let limits = SubagentLimits::from_density(ctx.preferences.density);
        let sep = glyphs.sep;

        let mut header = ViewLine::new(vec![
            ViewSpan::styled("subagent", ViewStyle::semantic(SemanticColor::Muted)),
            ViewSpan::styled(sep, ViewStyle::semantic(SemanticColor::Dim)),
            ViewSpan::styled(role.to_string(), role_style(role)),
            ViewSpan::styled(
                format!("  {}", status_label(status, has_report)),
                status_text_style(status),
            ),
        ]);
        if detached {
            header.push(ViewSpan::styled(
                format!("{sep}detached"),
                ViewStyle::semantic(SemanticColor::Dim),
            ));
        }
        if let Some(fork) = fork_turns.filter(|f| *f != "none" && !f.is_empty()) {
            header.push(ViewSpan::styled(
                format!("{sep}fork:{fork}"),
                ViewStyle::semantic(SemanticColor::Dim),
            ));
        }
        if step_count > 0 {
            let word = if step_count == 1 { "step" } else { "steps" };
            header.push(ViewSpan::styled(
                format!("{sep}{step_count} {word}"),
                ViewStyle::semantic(SemanticColor::Dim),
            ));
        }
        if let Some(secs) = elapsed_secs.filter(|s| *s > 0 || status.is_spinning()) {
            header.push(ViewSpan::styled(
                format!("{sep}{}", format_elapsed_compact(secs)),
                ViewStyle::semantic(SemanticColor::Dim),
            ));
        }
        if tokens > 0 {
            header.push(ViewSpan::styled(
                format!("{sep}{} tok", format_tokens(tokens)),
                ViewStyle::semantic(SemanticColor::Dim),
            ));
        }

        let mut body: Vec<ViewBlock> = Vec::new();
        if !task.trim().is_empty() {
            body.push(ViewBlock::Paragraph {
                text: task.trim().to_string(),
                style: if ctx.expanded {
                    ViewStyle::semantic(SemanticColor::Text)
                } else {
                    ViewStyle::semantic(SemanticColor::Muted)
                },
                max_lines: (!ctx.expanded).then_some(limits.task_lines),
                tail: false,
            });
        }

        if ctx.is_error {
            let msg = ctx
                .fallback_output
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(ctx.error_message)
                .unwrap_or("Spawn failed");
            let first = msg.lines().next().unwrap_or("Spawn failed");
            body.push(ViewBlock::Tree {
                nodes: vec![TreeNode::leaf(
                    None,
                    ViewLine::new(vec![ViewSpan::styled(
                        first.to_string(),
                        ViewStyle::semantic(SemanticColor::Error),
                    )]),
                )],
            });
            return Presentation {
                frame: FrameStyle::Rail {
                    color: rail_color(status),
                },
                icon: Some(status_icon(status, glyphs)),
                header,
                body,
                footer: None,
                collapsible: true,
            };
        }

        let mut tree_nodes: Vec<TreeNode> = Vec::new();
        if let Some(view) = &tracked {
            let steps_slice = if ctx.expanded {
                view.live.recent_steps.as_slice()
            } else {
                let total = view.live.recent_steps.len();
                let keep = if status.is_in_flight() {
                    limits
                        .running_steps
                        .saturating_sub(usize::from(view.live.active_tool.is_some()))
                } else {
                    0
                };
                let start = total.saturating_sub(keep);
                &view.live.recent_steps[start..]
            };

            if !ctx.expanded
                && status.is_in_flight()
                && view.live.recent_steps.len() > steps_slice.len()
            {
                let hidden = view.live.recent_steps.len() - steps_slice.len();
                tree_nodes.push(TreeNode::leaf(
                    None,
                    ViewLine::new(vec![ViewSpan::styled(
                        format!(
                            "{} {hidden} earlier steps ({} to expand)",
                            glyphs.ellipsis, ctx.expand_hint
                        ),
                        ViewStyle::semantic(SemanticColor::Dim),
                    )]),
                ));
            }

            for step in steps_slice {
                tree_nodes.push(tree_node_for_step(step, glyphs));
            }

            if let Some(active) = &view.live.active_tool {
                tree_nodes.push(tree_node_for_step(active, glyphs));
            } else if status.is_spinning()
                && let Some(preview) = &view.live.streaming_preview
            {
                tree_nodes.push(TreeNode::leaf(
                    Some(StatusIcon::symbol(
                        glyphs.streaming,
                        ViewStyle::semantic(SemanticColor::Accent),
                    )),
                    ViewLine::new(vec![ViewSpan::styled(
                        preview.clone(),
                        ViewStyle::semantic(SemanticColor::ThinkingText).italic(),
                    )]),
                ));
            }
        }

        if ctx.expanded {
            let agent_id = tracked
                .as_ref()
                .map(|v| v.id.as_str())
                .or(details_agent_id)
                .unwrap_or("");
            if !agent_id.is_empty() {
                let mut meta = ViewLine::new(vec![
                    ViewSpan::styled("id ", ViewStyle::semantic(SemanticColor::Dim)),
                    ViewSpan::styled(
                        agent_id.to_string(),
                        ViewStyle::semantic(SemanticColor::Muted),
                    ),
                ]);
                if let Some(model) = tracked.as_ref().and_then(|v| v.model.as_deref()) {
                    meta.push(ViewSpan::styled(
                        format!("{sep}model "),
                        ViewStyle::semantic(SemanticColor::Dim),
                    ));
                    meta.push(ViewSpan::styled(
                        model.to_string(),
                        ViewStyle::semantic(SemanticColor::Muted),
                    ));
                }
                if let Some(depth) = tracked.as_ref().map(|v| v.depth).filter(|d| *d > 1) {
                    meta.push(ViewSpan::styled(
                        format!("{sep}depth {depth}"),
                        ViewStyle::semantic(SemanticColor::Dim),
                    ));
                }
                tree_nodes.push(TreeNode::leaf(None, meta));
            }

            if !tree_nodes.is_empty() {
                body.push(ViewBlock::Tree { nodes: tree_nodes });
            }

            if let Some(report) = tracked.as_ref().and_then(|v| v.last_report.as_ref())
                && !report.summary.trim().is_empty()
            {
                body.push(ViewBlock::Markdown {
                    text: report.summary.clone(),
                    max_lines: None,
                });
            }

            return Presentation {
                frame: FrameStyle::Rail {
                    color: rail_color(status),
                },
                icon: Some(status_icon(status, glyphs)),
                header,
                body,
                footer: Some(ViewLine::new(vec![ViewSpan::styled(
                    format!("({} to collapse)", ctx.expand_hint),
                    ViewStyle::semantic(SemanticColor::Dim),
                )])),
                collapsible: true,
            };
        }

        let footer = if tree_nodes.is_empty() {
            Some(match status {
                ActivityStatus::Queued => ViewLine::new(vec![ViewSpan::styled(
                    "Queued for execution slot",
                    ViewStyle::semantic(SemanticColor::Dim),
                )]),
                ActivityStatus::Starting
                | ActivityStatus::Running
                | ActivityStatus::Interrupting => ViewLine::new(vec![ViewSpan::styled(
                    format!(
                        "Running in isolated session ({} for details)",
                        ctx.expand_hint
                    ),
                    ViewStyle::semantic(SemanticColor::Dim),
                )]),
                ActivityStatus::Failed => {
                    let err_line = tracked
                        .as_ref()
                        .and_then(|v| v.last_report.as_ref())
                        .and_then(|r| r.summary.lines().find(|l| !l.trim().is_empty()))
                        .unwrap_or("Failed");
                    ViewLine::new(vec![
                        ViewSpan::styled(
                            truncate_chars(err_line.trim(), 56),
                            ViewStyle::semantic(SemanticColor::Error),
                        ),
                        ViewSpan::styled(
                            format!(" ({} to expand)", ctx.expand_hint),
                            ViewStyle::semantic(SemanticColor::Dim),
                        ),
                    ])
                }
                ActivityStatus::Interrupted => ViewLine::new(vec![ViewSpan::styled(
                    format!("Interrupted ({} to expand)", ctx.expand_hint),
                    ViewStyle::semantic(SemanticColor::Warning),
                )]),
                ActivityStatus::TimedOut => ViewLine::new(vec![ViewSpan::styled(
                    format!("Timed out ({} to expand)", ctx.expand_hint),
                    ViewStyle::semantic(SemanticColor::Warning),
                )]),
                ActivityStatus::Completed => ViewLine::new(vec![ViewSpan::styled(
                    format!("({} to expand)", ctx.expand_hint),
                    ViewStyle::semantic(SemanticColor::Dim),
                )]),
            })
        } else {
            body.push(ViewBlock::Tree { nodes: tree_nodes });
            None
        };

        Presentation {
            frame: FrameStyle::Rail {
                color: rail_color(status),
            },
            icon: Some(status_icon(status, glyphs)),
            header,
            body,
            footer,
            collapsible: true,
        }
    }

    fn present_wait_agent(&self, ctx: &ToolPresentationContext<'_>) -> Presentation {
        let glyphs = SubagentGlyphs::from_icon_set(ctx.preferences.icon_set);
        let limits = SubagentLimits::from_density(ctx.preferences.density);
        let sep = glyphs.sep;
        let details = ctx.details();
        let targets: Vec<&str> = ctx
            .args
            .get("targets")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mode = details
            .and_then(|d| d.get("mode"))
            .and_then(Value::as_str)
            .or_else(|| ctx.args.get("mode").and_then(Value::as_str))
            .unwrap_or("any");

        if ctx.is_error {
            let msg = ctx
                .fallback_output
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(ctx.error_message)
                .unwrap_or("Wait failed");
            return Presentation {
                frame: FrameStyle::Rail {
                    color: rail_color(ActivityStatus::Failed),
                },
                icon: Some(status_icon(ActivityStatus::Failed, glyphs)),
                header: ViewLine::new(vec![
                    ViewSpan::styled("wait", ViewStyle::semantic(SemanticColor::Muted)),
                    ViewSpan::styled("  failed", ViewStyle::semantic(SemanticColor::Error)),
                ]),
                body: vec![ViewBlock::Tree {
                    nodes: vec![TreeNode::leaf(
                        None,
                        ViewLine::new(vec![ViewSpan::styled(
                            msg.lines().next().unwrap_or("Wait failed").to_string(),
                            ViewStyle::semantic(SemanticColor::Error),
                        )]),
                    )],
                }],
                footer: None,
                collapsible: true,
            };
        }

        if ctx.is_partial() {
            let role_labels: Vec<String> = targets
                .iter()
                .map(|id| self.resolve_target_role(id, ctx.activities))
                .collect();
            let target_summary = if role_labels.is_empty() {
                "subagents".to_string()
            } else {
                role_labels.join(", ")
            };
            let mut header = ViewLine::new(vec![
                ViewSpan::styled("wait", ViewStyle::semantic(SemanticColor::Muted)),
                ViewSpan::styled(sep, ViewStyle::semantic(SemanticColor::Dim)),
                ViewSpan::styled(
                    target_summary,
                    ViewStyle::semantic(SemanticColor::Accent).bold(),
                ),
                ViewSpan::styled(
                    format!("  waiting ({mode})"),
                    ViewStyle::semantic(SemanticColor::Muted),
                ),
            ]);
            if let Some(ms) = ctx.duration_ms.filter(|ms| *ms >= 1_000.0) {
                header.push(ViewSpan::styled(
                    format!("{sep}{}", format_duration_ms(ms)),
                    ViewStyle::semantic(SemanticColor::Dim),
                ));
            }
            let nodes: Vec<TreeNode> = targets
                .iter()
                .map(|target_id| {
                    if let Some(view) =
                        self.lookup_agent(Some(target_id), None, ctx.activities, "", "")
                    {
                        let st = view.effective_activity_status();
                        let mut label = ViewLine::new(vec![ViewSpan::styled(
                            view.profile.clone(),
                            role_style(&view.profile),
                        )]);
                        if let Some(active) = &view.live.active_tool {
                            label.push(ViewSpan::styled(
                                format!("{sep}{}", active.name),
                                ViewStyle::semantic(SemanticColor::Muted),
                            ));
                            if !active.summary.is_empty() {
                                label.push(ViewSpan::styled(
                                    format!(" {}", truncate_chars(&active.summary, 48)),
                                    ViewStyle::semantic(SemanticColor::Dim),
                                ));
                            }
                        } else {
                            label.push(ViewSpan::styled(
                                format!("{sep}{}", status_label(st, view.last_report.is_some())),
                                ViewStyle::semantic(SemanticColor::Dim),
                            ));
                        }
                        TreeNode::leaf(Some(status_icon(st, glyphs)), label)
                    } else {
                        TreeNode::leaf(
                            Some(StatusIcon::spinner(ViewStyle::semantic(
                                SemanticColor::Accent,
                            ))),
                            ViewLine::new(vec![ViewSpan::styled(
                                short_id(target_id).to_string(),
                                ViewStyle::semantic(SemanticColor::Muted),
                            )]),
                        )
                    }
                })
                .collect();
            let body = if nodes.is_empty() {
                Vec::new()
            } else {
                vec![ViewBlock::Tree { nodes }]
            };
            return Presentation {
                frame: FrameStyle::Rail {
                    color: rail_color(ActivityStatus::Running),
                },
                icon: Some(status_icon(ActivityStatus::Running, glyphs)),
                header,
                body,
                footer: None,
                collapsible: true,
            };
        }

        let timed_out = details
            .and_then(|d| d.get("timedOut"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let snapshots = details
            .and_then(|d| d.get("agents"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let messages = details
            .and_then(|d| d.get("messages"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let relevant: Vec<&Value> = if targets.is_empty() {
            snapshots.iter().collect()
        } else {
            let matched: Vec<&Value> = snapshots
                .iter()
                .filter(|snap| {
                    snap.get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| targets.contains(&id))
                })
                .collect();
            if matched.is_empty() {
                snapshots.iter().collect()
            } else {
                matched
            }
        };

        if timed_out {
            let mut header = ViewLine::new(vec![
                ViewSpan::styled("wait", ViewStyle::semantic(SemanticColor::Muted)),
                ViewSpan::styled(
                    format!("  window elapsed{sep}agents still running"),
                    ViewStyle::semantic(SemanticColor::Warning),
                ),
            ]);
            if let Some(ms) = ctx.duration_ms {
                header.push(ViewSpan::styled(
                    format!("{sep}{}", format_duration_ms(ms)),
                    ViewStyle::semantic(SemanticColor::Dim),
                ));
            }
            let nodes: Vec<TreeNode> = relevant
                .iter()
                .map(|snap| {
                    let role = snap.get("agent").and_then(Value::as_str).unwrap_or("agent");
                    let st = snap
                        .get("state")
                        .and_then(Value::as_str)
                        .and_then(parse_activity_status)
                        .unwrap_or(ActivityStatus::Running);
                    TreeNode::leaf(
                        Some(status_icon(st, glyphs)),
                        ViewLine::new(vec![
                            ViewSpan::styled(role.to_string(), role_style(role)),
                            ViewSpan::styled(
                                format!("{sep}{}", status_label(st, false)),
                                ViewStyle::semantic(SemanticColor::Dim),
                            ),
                        ]),
                    )
                })
                .collect();
            return Presentation {
                frame: FrameStyle::Rail {
                    color: rail_color(ActivityStatus::TimedOut),
                },
                icon: Some(status_icon(ActivityStatus::TimedOut, glyphs)),
                header,
                body: vec![ViewBlock::Tree { nodes }],
                footer: None,
                collapsible: true,
            };
        }

        if relevant.len() == 1 && messages.is_empty() {
            let snap = relevant[0];
            let agent_id = snap.get("id").and_then(Value::as_str).unwrap_or("");
            let role = snap
                .get("agent")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| self.resolve_target_role(agent_id, ctx.activities));
            let report = snap.get("lastReport").and_then(parse_report_value);
            let tracked_toks = self
                .lookup_agent(Some(agent_id), None, ctx.activities, "", "")
                .map_or(0, |v| v.effective_tokens());
            let usage_toks = snap
                .get("usage")
                .map(usage_tokens_json)
                .unwrap_or(0)
                .max(report.as_ref().map_or(0, |r| r.total_tokens))
                .max(tracked_toks);
            let status = report
                .as_ref()
                .and_then(|r| parse_activity_status(&r.outcome))
                .or_else(|| {
                    snap.get("state")
                        .and_then(Value::as_str)
                        .and_then(parse_activity_status)
                })
                .unwrap_or(ActivityStatus::Completed);
            let summary = report.as_ref().map_or("", |r| r.summary.as_str());
            return build_single_report_presentation(
                &role,
                agent_id,
                status,
                summary,
                report.as_ref().is_some_and(|r| r.truncated),
                usage_toks,
                ctx.duration_ms,
                ctx.expanded,
                ctx.expand_hint,
                ctx.preferences,
            );
        }

        let mut header = ViewLine::new(vec![
            ViewSpan::styled("subagents", ViewStyle::semantic(SemanticColor::Muted)),
            ViewSpan::styled(
                format!("{sep}{} settled ({mode})", relevant.len()),
                ViewStyle::semantic(SemanticColor::Text).bold(),
            ),
        ]);
        if let Some(ms) = ctx.duration_ms {
            header.push(ViewSpan::styled(
                format!("{sep}{}", format_duration_ms(ms)),
                ViewStyle::semantic(SemanticColor::Dim),
            ));
        }

        let mut nodes: Vec<TreeNode> = Vec::new();
        for msg in &messages {
            let from = msg
                .get("from")
                .and_then(Value::as_str)
                .map(|id| self.resolve_target_role(id, ctx.activities))
                .unwrap_or_else(|| "agent".to_string());
            let text = msg.get("message").and_then(Value::as_str).unwrap_or("");
            let mut node = TreeNode::leaf(
                Some(StatusIcon::symbol(
                    glyphs.message,
                    ViewStyle::semantic(SemanticColor::Accent),
                )),
                ViewLine::new(vec![
                    ViewSpan::styled(from.clone(), role_style(&from)),
                    ViewSpan::styled(
                        format!("{sep}message"),
                        ViewStyle::semantic(SemanticColor::Dim),
                    ),
                ]),
            );
            if !text.trim().is_empty() {
                node = node.with_body(vec![ViewBlock::Markdown {
                    text: text.trim().to_string(),
                    max_lines: (!ctx.expanded).then_some(limits.multi_message_lines),
                }]);
            }
            nodes.push(node);
        }

        for snap in &relevant {
            let agent_id = snap.get("id").and_then(Value::as_str).unwrap_or("");
            let role = snap.get("agent").and_then(Value::as_str).unwrap_or("agent");
            let report = snap.get("lastReport").and_then(parse_report_value);
            let status = report
                .as_ref()
                .and_then(|r| parse_activity_status(&r.outcome))
                .or_else(|| {
                    snap.get("state")
                        .and_then(Value::as_str)
                        .and_then(parse_activity_status)
                })
                .unwrap_or(ActivityStatus::Completed);
            let toks = snap
                .get("usage")
                .map(usage_tokens_json)
                .unwrap_or(0)
                .max(report.as_ref().map_or(0, |r| r.total_tokens));
            let mut label = ViewLine::new(vec![
                ViewSpan::styled(role.to_string(), role_style(role)),
                ViewSpan::styled(
                    format!("{sep}{}", status_label(status, report.is_some())),
                    status_text_style(status),
                ),
            ]);
            if toks > 0 {
                label.push(ViewSpan::styled(
                    format!("{sep}{} tok", format_tokens(toks)),
                    ViewStyle::semantic(SemanticColor::Dim),
                ));
            }
            if ctx.expanded && !agent_id.is_empty() {
                label.push(ViewSpan::styled(
                    format!("{sep}{agent_id}"),
                    ViewStyle::semantic(SemanticColor::Dim),
                ));
            }
            let mut node = TreeNode::leaf(Some(status_icon(status, glyphs)), label);
            if let Some(rep) = &report
                && !rep.summary.trim().is_empty()
            {
                node = node.with_body(vec![ViewBlock::Markdown {
                    text: rep.summary.clone(),
                    max_lines: (!ctx.expanded).then_some(limits.multi_report_lines),
                }]);
            }
            nodes.push(node);
        }

        let hint = if ctx.expanded {
            format!("({} to collapse)", ctx.expand_hint)
        } else {
            format!("({} to expand)", ctx.expand_hint)
        };
        Presentation {
            frame: FrameStyle::Rail {
                color: rail_color(ActivityStatus::Completed),
            },
            icon: Some(status_icon(ActivityStatus::Completed, glyphs)),
            header,
            body: vec![ViewBlock::Tree { nodes }],
            footer: Some(ViewLine::new(vec![ViewSpan::styled(
                hint,
                ViewStyle::semantic(SemanticColor::Dim),
            )])),
            collapsible: true,
        }
    }

    fn present_followup(&self, ctx: &ToolPresentationContext<'_>) -> Presentation {
        let glyphs = SubagentGlyphs::from_icon_set(ctx.preferences.icon_set);
        let limits = SubagentLimits::from_density(ctx.preferences.density);
        let sep = glyphs.sep;
        let details = ctx.details();
        let target = details
            .and_then(|d| d.get("agentId"))
            .and_then(Value::as_str)
            .or_else(|| ctx.args.get("target").and_then(Value::as_str))
            .unwrap_or("");
        let role = self.resolve_target_role(target, ctx.activities);
        let task = ctx.args.get("task").and_then(Value::as_str).unwrap_or("");
        let started = details
            .and_then(|d| d.get("started"))
            .and_then(Value::as_bool);

        let (icon, status_label_text) = if ctx.is_error {
            (
                status_icon(ActivityStatus::Failed, glyphs),
                "follow-up failed".to_string(),
            )
        } else if ctx.is_partial() {
            (
                status_icon(ActivityStatus::Running, glyphs),
                "sending follow-up".to_string(),
            )
        } else {
            let label = match started {
                Some(true) => format!("follow-up{sep}new turn"),
                Some(false) => format!("follow-up{sep}queued in active turn"),
                None => "follow-up".to_string(),
            };
            (
                StatusIcon::symbol(glyphs.followup, ViewStyle::semantic(SemanticColor::Accent)),
                label,
            )
        };

        let header = ViewLine::new(vec![
            ViewSpan::styled("subagent", ViewStyle::semantic(SemanticColor::Muted)),
            ViewSpan::styled(sep, ViewStyle::semantic(SemanticColor::Dim)),
            ViewSpan::styled(role.clone(), role_style(&role)),
            ViewSpan::styled(
                format!("  {status_label_text}"),
                ViewStyle::semantic(SemanticColor::Muted),
            ),
        ]);

        let mut body = Vec::new();
        if ctx.is_error {
            let msg = ctx
                .fallback_output
                .filter(|s| !s.trim().is_empty())
                .or(ctx.error_message)
                .unwrap_or("Failed");
            body.push(ViewBlock::Tree {
                nodes: vec![TreeNode::leaf(
                    None,
                    ViewLine::new(vec![ViewSpan::styled(
                        msg.lines().next().unwrap_or("Failed").to_string(),
                        ViewStyle::semantic(SemanticColor::Error),
                    )]),
                )],
            });
        } else if !task.trim().is_empty() {
            body.push(ViewBlock::Paragraph {
                text: task.trim().to_string(),
                style: ViewStyle::semantic(SemanticColor::Text),
                max_lines: (!ctx.expanded).then_some(limits.task_lines),
                tail: false,
            });
        }

        Presentation {
            frame: FrameStyle::Rail {
                color: rail_color(if ctx.is_error {
                    ActivityStatus::Failed
                } else {
                    ActivityStatus::Completed
                }),
            },
            icon: Some(icon),
            header,
            body,
            footer: None,
            collapsible: true,
        }
    }

    fn present_send_message(&self, ctx: &ToolPresentationContext<'_>) -> Presentation {
        let glyphs = SubagentGlyphs::from_icon_set(ctx.preferences.icon_set);
        let limits = SubagentLimits::from_density(ctx.preferences.density);
        let details = ctx.details();
        let target = details
            .and_then(|d| d.get("target"))
            .and_then(Value::as_str)
            .or_else(|| ctx.args.get("target").and_then(Value::as_str))
            .unwrap_or("parent");
        let role = self.resolve_target_role(target, ctx.activities);
        let message = ctx
            .args
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("");
        let delivery = details
            .and_then(|d| d.get("acceptedAs"))
            .and_then(Value::as_str);

        let mut header = ViewLine::new(vec![
            ViewSpan::styled(
                format!("subagent {} ", glyphs.arrow),
                ViewStyle::semantic(SemanticColor::Muted),
            ),
            ViewSpan::styled(role.clone(), role_style(&role)),
        ]);
        if let Some(mode) = delivery {
            header.push(ViewSpan::styled(
                format!("  delivered ({mode})"),
                ViewStyle::semantic(SemanticColor::Dim),
            ));
        }

        let mut body = Vec::new();
        if ctx.is_error {
            let msg = ctx
                .fallback_output
                .filter(|s| !s.trim().is_empty())
                .or(ctx.error_message)
                .unwrap_or("Failed");
            body.push(ViewBlock::Tree {
                nodes: vec![TreeNode::leaf(
                    None,
                    ViewLine::new(vec![ViewSpan::styled(
                        msg.lines().next().unwrap_or("Failed").to_string(),
                        ViewStyle::semantic(SemanticColor::Error),
                    )]),
                )],
            });
        } else if !message.trim().is_empty() {
            body.push(ViewBlock::Paragraph {
                text: message.trim().to_string(),
                style: ViewStyle::semantic(SemanticColor::Muted),
                max_lines: (!ctx.expanded).then_some(limits.task_lines),
                tail: false,
            });
        }

        Presentation {
            frame: FrameStyle::Rail {
                color: rail_color(if ctx.is_error {
                    ActivityStatus::Failed
                } else {
                    ActivityStatus::Completed
                }),
            },
            icon: Some(if ctx.is_error {
                status_icon(ActivityStatus::Failed, glyphs)
            } else {
                StatusIcon::symbol(glyphs.message, ViewStyle::semantic(SemanticColor::Accent))
            }),
            header,
            body,
            footer: None,
            collapsible: true,
        }
    }

    fn present_interrupt(&self, ctx: &ToolPresentationContext<'_>) -> Presentation {
        let glyphs = SubagentGlyphs::from_icon_set(ctx.preferences.icon_set);
        let sep = glyphs.sep;
        let details = ctx.details();
        let snap = details.and_then(|d| d.get("agent"));
        let target = snap
            .and_then(|a| a.get("id"))
            .and_then(Value::as_str)
            .or_else(|| ctx.args.get("target").and_then(Value::as_str))
            .unwrap_or("");
        let role = snap
            .and_then(|a| a.get("agent"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.resolve_target_role(target, ctx.activities));

        let header = ViewLine::new(vec![
            ViewSpan::styled("subagent", ViewStyle::semantic(SemanticColor::Muted)),
            ViewSpan::styled(sep, ViewStyle::semantic(SemanticColor::Dim)),
            ViewSpan::styled(role.clone(), role_style(&role)),
            ViewSpan::styled(
                if ctx.is_error {
                    "  interrupt failed"
                } else {
                    "  interrupt requested"
                },
                ViewStyle::semantic(if ctx.is_error {
                    SemanticColor::Error
                } else {
                    SemanticColor::Warning
                }),
            ),
        ]);

        let body_text = if ctx.is_error {
            ctx.fallback_output
                .filter(|s| !s.trim().is_empty())
                .or(ctx.error_message)
                .and_then(|s| s.lines().next())
                .unwrap_or("Failed")
                .to_string()
        } else {
            format!("Active turn cancelled{sep}session preserved")
        };

        Presentation {
            frame: FrameStyle::Rail {
                color: rail_color(if ctx.is_error {
                    ActivityStatus::Failed
                } else {
                    ActivityStatus::Interrupted
                }),
            },
            icon: Some(if ctx.is_error {
                status_icon(ActivityStatus::Failed, glyphs)
            } else {
                status_icon(ActivityStatus::Interrupted, glyphs)
            }),
            header,
            body: vec![ViewBlock::Tree {
                nodes: vec![TreeNode::leaf(
                    None,
                    ViewLine::new(vec![ViewSpan::styled(
                        body_text,
                        ViewStyle::semantic(if ctx.is_error {
                            SemanticColor::Error
                        } else {
                            SemanticColor::Dim
                        }),
                    )]),
                )],
            }],
            footer: None,
            collapsible: false,
        }
    }

    fn present_list_agents(&self, ctx: &ToolPresentationContext<'_>) -> Presentation {
        let glyphs = SubagentGlyphs::from_icon_set(ctx.preferences.icon_set);
        let sep = glyphs.sep;
        if ctx.is_error {
            let msg = ctx
                .fallback_output
                .filter(|s| !s.trim().is_empty())
                .or(ctx.error_message)
                .unwrap_or("Failed");
            return Presentation {
                frame: FrameStyle::Rail {
                    color: rail_color(ActivityStatus::Failed),
                },
                icon: Some(status_icon(ActivityStatus::Failed, glyphs)),
                header: ViewLine::new(vec![ViewSpan::styled(
                    "subagents  failed",
                    ViewStyle::semantic(SemanticColor::Error),
                )]),
                body: vec![ViewBlock::Tree {
                    nodes: vec![TreeNode::leaf(
                        None,
                        ViewLine::new(vec![ViewSpan::styled(
                            msg.lines().next().unwrap_or("Failed").to_string(),
                            ViewStyle::semantic(SemanticColor::Error),
                        )]),
                    )],
                }],
                footer: None,
                collapsible: false,
            };
        }

        let agents = ctx
            .details()
            .and_then(|d| d.get("agents"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let active_count = agents
            .iter()
            .filter(|a| {
                a.get("state")
                    .and_then(Value::as_str)
                    .and_then(parse_activity_status)
                    .is_some_and(ActivityStatus::is_in_flight)
            })
            .count();

        let mut header = ViewLine::new(vec![
            ViewSpan::styled("subagents", ViewStyle::semantic(SemanticColor::Muted)),
            ViewSpan::styled(
                format!("{sep}{} total", agents.len()),
                ViewStyle::semantic(SemanticColor::Text).bold(),
            ),
        ]);
        if active_count > 0 {
            header.push(ViewSpan::styled(
                format!(" ({active_count} active)"),
                ViewStyle::semantic(SemanticColor::Accent),
            ));
        }

        let nodes = if agents.is_empty() {
            vec![TreeNode::leaf(
                None,
                ViewLine::new(vec![ViewSpan::styled(
                    "No descendant agents",
                    ViewStyle::semantic(SemanticColor::Dim),
                )]),
            )]
        } else {
            agents
                .iter()
                .map(|snap| {
                    let id = snap.get("id").and_then(Value::as_str).unwrap_or("");
                    let role = snap.get("agent").and_then(Value::as_str).unwrap_or("agent");
                    let has_report = snap.get("lastReport").is_some_and(|v| !v.is_null());
                    let status = snap
                        .get("state")
                        .and_then(Value::as_str)
                        .and_then(parse_activity_status)
                        .unwrap_or(ActivityStatus::Completed);
                    let toks = snap.get("usage").map(usage_tokens_json).unwrap_or(0);
                    let mut label = ViewLine::new(vec![
                        ViewSpan::styled(role.to_string(), role_style(role)),
                        ViewSpan::styled(
                            format!("{sep}{}", status_label(status, has_report)),
                            status_text_style(status),
                        ),
                    ]);
                    if toks > 0 {
                        label.push(ViewSpan::styled(
                            format!("{sep}{} tok", format_tokens(toks)),
                            ViewStyle::semantic(SemanticColor::Dim),
                        ));
                    }
                    if ctx.expanded && !id.is_empty() {
                        label.push(ViewSpan::styled(
                            format!("{sep}{id}"),
                            ViewStyle::semantic(SemanticColor::Dim),
                        ));
                    }
                    TreeNode::leaf(Some(status_icon(status, glyphs)), label)
                })
                .collect()
        };

        Presentation {
            frame: FrameStyle::Rail {
                color: rail_color(ActivityStatus::Completed),
            },
            icon: Some(StatusIcon::symbol(
                glyphs.list,
                ViewStyle::semantic(SemanticColor::Accent),
            )),
            header,
            body: vec![ViewBlock::Tree { nodes }],
            footer: None,
            collapsible: true,
        }
    }

    fn present_agent_settled(
        &self,
        ctx: &MessagePresentationContext<'_>,
        raw_body: &str,
    ) -> Presentation {
        let details = ctx.details();
        let agent_id = details
            .and_then(|d| d.get("agentId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let role = details
            .and_then(|d| d.get("agent"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.resolve_target_role(agent_id, ctx.activities));
        let report = details
            .and_then(|d| d.get("report"))
            .and_then(parse_report_value);
        let status = report
            .as_ref()
            .and_then(|r| parse_activity_status(&r.outcome))
            .unwrap_or(ActivityStatus::Completed);
        let summary = report
            .as_ref()
            .map(|r| r.summary.as_str())
            .unwrap_or_else(|| strip_settled_preamble(raw_body));
        let tracked_toks = self
            .lookup_agent(Some(agent_id), None, ctx.activities, "", "")
            .map_or(0, |v| v.effective_tokens());
        let tokens = report
            .as_ref()
            .map_or(0, |r| r.total_tokens)
            .max(tracked_toks);

        build_single_report_presentation(
            &role,
            agent_id,
            status,
            summary,
            report.as_ref().is_some_and(|r| r.truncated),
            tokens,
            None,
            ctx.expanded,
            ctx.expand_hint,
            ctx.preferences,
        )
    }

    fn present_agent_message(
        &self,
        ctx: &MessagePresentationContext<'_>,
        raw_body: &str,
    ) -> Presentation {
        let glyphs = SubagentGlyphs::from_icon_set(ctx.preferences.icon_set);
        let limits = SubagentLimits::from_density(ctx.preferences.density);
        let (sender_id, message_body) = parse_agent_message_body(raw_body);
        let sender_label = sender_id
            .map(|id| self.resolve_target_role(id, ctx.activities))
            .unwrap_or_else(|| "parent".to_string());

        let header = ViewLine::new(vec![
            ViewSpan::styled("subagent", ViewStyle::semantic(SemanticColor::Muted)),
            ViewSpan::styled(glyphs.sep, ViewStyle::semantic(SemanticColor::Dim)),
            ViewSpan::styled(sender_label.clone(), role_style(&sender_label)),
            ViewSpan::styled("  message", ViewStyle::semantic(SemanticColor::Muted)),
        ]);

        let mut body = Vec::new();
        if !message_body.trim().is_empty() {
            body.push(ViewBlock::Markdown {
                text: message_body.trim().to_string(),
                max_lines: (!ctx.expanded).then_some(limits.report_lines),
            });
        }

        let footer = if ctx.expanded {
            if let Some(event_id) = ctx
                .details()
                .and_then(|d| d.get("sourceRecordId"))
                .and_then(Value::as_str)
            {
                body.push(ViewBlock::Tree {
                    nodes: vec![TreeNode::leaf(
                        None,
                        ViewLine::new(vec![
                            ViewSpan::styled("event ", ViewStyle::semantic(SemanticColor::Dim)),
                            ViewSpan::styled(
                                event_id.to_string(),
                                ViewStyle::semantic(SemanticColor::Muted),
                            ),
                        ]),
                    )],
                });
            }
            Some(ViewLine::new(vec![ViewSpan::styled(
                format!("({} to collapse)", ctx.expand_hint),
                ViewStyle::semantic(SemanticColor::Dim),
            )]))
        } else {
            None
        };

        Presentation {
            frame: FrameStyle::Rail {
                color: rail_color(ActivityStatus::Completed),
            },
            icon: Some(StatusIcon::symbol(
                glyphs.message,
                ViewStyle::semantic(SemanticColor::Accent),
            )),
            header,
            body,
            footer,
            collapsible: true,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_single_report_presentation(
    role: &str,
    agent_id: &str,
    status: ActivityStatus,
    summary: &str,
    truncated: bool,
    tokens: u64,
    duration_ms: Option<f64>,
    expanded: bool,
    expand_hint: &str,
    preferences: PresentationPreferences,
) -> Presentation {
    let glyphs = SubagentGlyphs::from_icon_set(preferences.icon_set);
    let limits = SubagentLimits::from_density(preferences.density);
    let sep = glyphs.sep;

    let mut header = ViewLine::new(vec![
        ViewSpan::styled("subagent", ViewStyle::semantic(SemanticColor::Muted)),
        ViewSpan::styled(sep, ViewStyle::semantic(SemanticColor::Dim)),
        ViewSpan::styled(role.to_string(), role_style(role)),
        ViewSpan::styled(
            format!("  {}", status_label(status, true)),
            status_text_style(status),
        ),
    ]);
    if let Some(ms) = duration_ms.filter(|ms| *ms >= 100.0) {
        header.push(ViewSpan::styled(
            format!("{sep}{}", format_duration_ms(ms)),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }
    if tokens > 0 {
        header.push(ViewSpan::styled(
            format!("{sep}{} tok", format_tokens(tokens)),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }
    if truncated {
        header.push(ViewSpan::styled(
            format!("{sep}truncated"),
            ViewStyle::semantic(SemanticColor::Warning),
        ));
    }

    let mut body = Vec::new();
    if !summary.trim().is_empty() {
        body.push(ViewBlock::Markdown {
            text: summary.trim().to_string(),
            max_lines: (!expanded).then_some(limits.report_lines),
        });
    }

    let footer = if expanded {
        if !agent_id.is_empty() {
            body.push(ViewBlock::Tree {
                nodes: vec![TreeNode::leaf(
                    None,
                    ViewLine::new(vec![
                        ViewSpan::styled("id ", ViewStyle::semantic(SemanticColor::Dim)),
                        ViewSpan::styled(
                            agent_id.to_string(),
                            ViewStyle::semantic(SemanticColor::Muted),
                        ),
                    ]),
                )],
            });
        }
        Some(ViewLine::new(vec![ViewSpan::styled(
            format!("({expand_hint} to collapse)"),
            ViewStyle::semantic(SemanticColor::Dim),
        )]))
    } else {
        Some(ViewLine::new(vec![ViewSpan::styled(
            format!("({expand_hint} for details)"),
            ViewStyle::semantic(SemanticColor::Dim),
        )]))
    };

    Presentation {
        frame: FrameStyle::Rail {
            color: rail_color(status),
        },
        icon: Some(status_icon(status, glyphs)),
        header,
        body,
        footer,
        collapsible: true,
    }
}

fn tree_node_for_step(step: &LiveToolStep, glyphs: SubagentGlyphs) -> TreeNode {
    let (icon, name_style) = match step.status {
        LiveToolStepStatus::Running => (
            StatusIcon::spinner(ViewStyle::semantic(SemanticColor::Accent)),
            ViewStyle::semantic(SemanticColor::Text).bold(),
        ),
        LiveToolStepStatus::Succeeded => (
            StatusIcon::symbol(glyphs.done, ViewStyle::semantic(SemanticColor::Success)),
            ViewStyle::semantic(SemanticColor::Muted),
        ),
        LiveToolStepStatus::Failed => (
            StatusIcon::symbol(glyphs.fail, ViewStyle::semantic(SemanticColor::Error)),
            ViewStyle::semantic(SemanticColor::Error),
        ),
    };
    let mut label = ViewLine::new(vec![ViewSpan::styled(step.name.clone(), name_style)]);
    if !step.summary.is_empty() {
        label.push(ViewSpan::styled(
            format!(" {}", truncate_chars(&step.summary, 52)),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }
    if let Some(ms) = step.duration_ms.filter(|ms| *ms >= 100.0) {
        label.push(ViewSpan::styled(
            format!(" ({})", format_duration_ms(ms)),
            ViewStyle::semantic(SemanticColor::Dim),
        ));
    }
    TreeNode::leaf(Some(icon), label)
}

pub(crate) fn summarize_child_tool_args(
    name: &str,
    args: Option<&Arc<serde_json::value::RawValue>>,
) -> String {
    let Some(raw) = args else {
        return String::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(raw.get()) else {
        return String::new();
    };
    let pick = |keys: &[&str]| -> Option<String> {
        for key in keys {
            if let Some(val) = parsed.get(*key).and_then(Value::as_str) {
                let clean = single_line(val);
                if !clean.is_empty() {
                    return Some(truncate_chars(&clean, 56));
                }
            }
        }
        None
    };

    match name {
        "read" | "write" | "edit" | "hashline_edit" => {
            pick(&["path", "file_path", "filePath"]).unwrap_or_default()
        }
        "bash" | "powershell" => pick(&["command", "cmd"]).unwrap_or_default(),
        "grep" => {
            let pattern = pick(&["pattern", "query"]).unwrap_or_default();
            if let Some(path) = pick(&["path", "glob"])
                && !pattern.is_empty()
            {
                truncate_chars(&format!("{pattern} in {path}"), 56)
            } else {
                pattern
            }
        }
        "find" | "ls" | "glob" => pick(&["pattern", "path", "glob"]).unwrap_or_default(),
        "spawn_agent" => {
            let role = pick(&["agent"]).unwrap_or_else(|| "agent".to_string());
            if let Some(task) = pick(&["task"]) {
                truncate_chars(&format!("{role} · {task}"), 56)
            } else {
                role
            }
        }
        _ => pick(&[
            "path", "command", "query", "pattern", "url", "target", "task",
        ])
        .unwrap_or_default(),
    }
}

pub(crate) fn compact_preview_line(text: &str, max_chars: usize) -> Option<String> {
    let last_non_empty = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let clean = single_line(last_non_empty);
    (!clean.is_empty()).then(|| truncate_chars(&clean, max_chars))
}

fn role_style(role: &str) -> ViewStyle {
    let color = match role {
        "scout" | "research" | "researcher" | "explore" | "explorer" => {
            StyleColor::slot("subagent.role.scout", SemanticColor::Info)
        }
        "worker" | "coder" | "developer" | "implementer" | "develop" => {
            StyleColor::slot("subagent.role.worker", SemanticColor::Accent)
        }
        "reviewer" | "review" | "auditor" => {
            StyleColor::slot("subagent.role.reviewer", SemanticColor::Warning)
        }
        "oracle" | "advisor" | "architect" | "planner" => {
            StyleColor::slot("subagent.role.oracle", SemanticColor::Info)
        }
        "delegate" | "coordinator" => {
            StyleColor::slot("subagent.role.delegate", SemanticColor::Success)
        }
        _ => StyleColor::slot("subagent.role.default", SemanticColor::Accent),
    };
    ViewStyle::fg(color).bold()
}

fn rail_color(status: ActivityStatus) -> StyleColor {
    match status {
        ActivityStatus::Starting | ActivityStatus::Running | ActivityStatus::Interrupting => {
            StyleColor::slot("subagent.rail.active", SemanticColor::BorderAccent)
        }
        ActivityStatus::Failed => StyleColor::slot("subagent.rail.error", SemanticColor::Error),
        _ => StyleColor::slot("subagent.rail.idle", SemanticColor::BorderMuted),
    }
}

fn status_icon(status: ActivityStatus, glyphs: SubagentGlyphs) -> StatusIcon {
    match status {
        ActivityStatus::Queued => {
            StatusIcon::symbol(glyphs.queued, ViewStyle::semantic(SemanticColor::Muted))
        }
        ActivityStatus::Starting | ActivityStatus::Running | ActivityStatus::Interrupting => {
            StatusIcon::spinner(ViewStyle::semantic(SemanticColor::Accent))
        }
        ActivityStatus::Completed => {
            StatusIcon::symbol(glyphs.done, ViewStyle::semantic(SemanticColor::Success))
        }
        ActivityStatus::Failed => {
            StatusIcon::symbol(glyphs.fail, ViewStyle::semantic(SemanticColor::Error))
        }
        ActivityStatus::Interrupted => StatusIcon::symbol(
            glyphs.interrupted,
            ViewStyle::semantic(SemanticColor::Warning),
        ),
        ActivityStatus::TimedOut => StatusIcon::symbol(
            glyphs.timed_out,
            ViewStyle::semantic(SemanticColor::Warning),
        ),
    }
}

fn status_text_style(status: ActivityStatus) -> ViewStyle {
    match status {
        ActivityStatus::Queued => ViewStyle::semantic(SemanticColor::Dim),
        ActivityStatus::Starting | ActivityStatus::Running => {
            ViewStyle::semantic(SemanticColor::Accent)
        }
        ActivityStatus::Interrupting | ActivityStatus::Interrupted | ActivityStatus::TimedOut => {
            ViewStyle::semantic(SemanticColor::Warning)
        }
        ActivityStatus::Completed => ViewStyle::semantic(SemanticColor::Muted),
        ActivityStatus::Failed => ViewStyle::semantic(SemanticColor::Error),
    }
}

fn status_label(status: ActivityStatus, has_report: bool) -> &'static str {
    match status {
        ActivityStatus::Queued => "queued",
        ActivityStatus::Starting => "starting",
        ActivityStatus::Running => "running",
        ActivityStatus::Interrupting => "interrupting",
        ActivityStatus::Completed => {
            if has_report {
                "completed"
            } else {
                "idle"
            }
        }
        ActivityStatus::Failed => "failed",
        ActivityStatus::Interrupted => "interrupted",
        ActivityStatus::TimedOut => "timed out",
    }
}

fn parse_activity_status(raw: &str) -> Option<ActivityStatus> {
    match raw {
        "queued" => Some(ActivityStatus::Queued),
        "starting" => Some(ActivityStatus::Starting),
        "running" => Some(ActivityStatus::Running),
        "interrupting" => Some(ActivityStatus::Interrupting),
        "idle" | "succeeded" | "completed" => Some(ActivityStatus::Completed),
        "failed" => Some(ActivityStatus::Failed),
        "interrupted" => Some(ActivityStatus::Interrupted),
        "timed_out" => Some(ActivityStatus::TimedOut),
        _ => None,
    }
}

struct ParsedReport {
    outcome: String,
    summary: String,
    truncated: bool,
    total_tokens: u64,
}

fn parse_report_value(value: &Value) -> Option<ParsedReport> {
    if value.is_null() {
        return None;
    }
    Some(ParsedReport {
        outcome: value
            .get("outcome")
            .and_then(Value::as_str)
            .unwrap_or("succeeded")
            .to_string(),
        summary: value
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        truncated: value
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        total_tokens: value.get("usage").map(usage_tokens_json).unwrap_or(0),
    })
}

fn agent_view_from_activity(activity: &ActivitySnapshot) -> Option<AgentView> {
    let raw = activity.detail.as_ref()?;
    let detail: Value = serde_json::from_str(raw.get()).ok()?;
    let profile = detail
        .get("agent")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let task = detail
        .get("task")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let model = detail
        .get("model")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let depth = detail
        .get("depth")
        .and_then(Value::as_u64)
        .and_then(|d| usize::try_from(d).ok())
        .unwrap_or(1);
    let detached = detail
        .get("detached")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let step_count = detail
        .get("stepCount")
        .and_then(Value::as_u64)
        .and_then(|c| usize::try_from(c).ok())
        .unwrap_or(0);
    let live_tokens = detail.get("tokens").and_then(Value::as_u64).unwrap_or(0);
    let recent_steps = detail
        .get("recentSteps")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_live_step).collect())
        .unwrap_or_default();
    let active_tool = detail.get("activeTool").and_then(parse_live_step);
    let streaming_preview = detail
        .get("streamingPreview")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let last_report = detail
        .get("lastReport")
        .and_then(|v| serde_json::from_value::<AgentTaskReport>(v.clone()).ok());
    let state = match activity.status {
        ActivityStatus::Queued => AgentState::Queued,
        ActivityStatus::Starting => AgentState::Starting,
        ActivityStatus::Running => AgentState::Running,
        ActivityStatus::Interrupting => AgentState::Interrupting,
        ActivityStatus::Completed => AgentState::Idle,
        ActivityStatus::Failed => AgentState::Failed,
        ActivityStatus::Interrupted => AgentState::Interrupted,
        ActivityStatus::TimedOut => AgentState::TimedOut,
    };
    Some(AgentView {
        id: activity.id.as_str().to_string(),
        profile,
        model,
        task,
        state,
        detached,
        depth,
        last_report,
        total_tokens: live_tokens,
        created_at: activity.started_at_ms.unwrap_or(0),
        updated_at: activity.updated_at_ms.unwrap_or(0),
        live: AgentLiveProgress {
            started_at_ms: activity.started_at_ms,
            active_tool,
            recent_steps,
            step_count,
            streaming_text: String::new(),
            streaming_preview,
            live_tokens,
        },
    })
}

fn parse_live_step(value: &Value) -> Option<LiveToolStep> {
    let name = value.get("name").and_then(Value::as_str)?.to_string();
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let summary = value
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let status = match value.get("status").and_then(Value::as_str) {
        Some("running") => LiveToolStepStatus::Running,
        Some("failed") => LiveToolStepStatus::Failed,
        _ => LiveToolStepStatus::Succeeded,
    };
    let duration_ms = value.get("durationMs").and_then(Value::as_f64);
    Some(LiveToolStep {
        id,
        name,
        summary,
        status,
        duration_ms,
    })
}

fn usage_tokens_json(value: &Value) -> u64 {
    if let Some(total) = value
        .get("totalTokens")
        .or_else(|| value.get("total_tokens"))
        .and_then(Value::as_u64)
        && total > 0
    {
        return total;
    }
    let input = value.get("input").and_then(Value::as_u64).unwrap_or(0);
    let output = value.get("output").and_then(Value::as_u64).unwrap_or(0);
    let cache_read = value
        .get("cacheRead")
        .or_else(|| value.get("cache_read"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write = value
        .get("cacheWrite")
        .or_else(|| value.get("cache_write"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    input
        .saturating_add(output)
        .saturating_add(cache_read)
        .saturating_add(cache_write)
}

fn extract_custom_body(entry: &Value, fallback: &str, custom_type: &str) -> String {
    if let Some(text) = entry.get("content").and_then(Value::as_str) {
        return text.to_string();
    }
    if let Some(blocks) = entry.get("content").and_then(Value::as_array) {
        let joined = blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        if !joined.is_empty() {
            return joined;
        }
    }
    fallback
        .strip_prefix(&format!("[{custom_type}]\n"))
        .unwrap_or(fallback)
        .to_string()
}

fn strip_settled_preamble(body: &str) -> &str {
    if let Some(rest) = body.strip_prefix("Agent ")
        && let Some((_, after)) = rest.split_once(" finished with outcome ")
        && let Some((_, summary)) = after.split_once("\n\n")
    {
        return summary;
    }
    body
}

fn parse_agent_message_body(body: &str) -> (Option<&str>, &str) {
    if let Some(rest) = body.strip_prefix("Message from agent ")
        && let Some((agent_id, message)) = rest.split_once(":\n")
    {
        return (Some(agent_id.trim()), message);
    }
    (None, body)
}

fn short_id(id: &str) -> &str {
    let trimmed = id.trim();
    if trimmed.len() > 8 {
        &trimmed[..8]
    } else if trimmed.is_empty() {
        "agent"
    } else {
        trimmed
    }
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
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

fn format_tokens(count: u64) -> String {
    if count < 1_000 {
        count.to_string()
    } else if count < 10_000 {
        let tenths = (count as f64 / 100.0).round() / 10.0;
        format!("{tenths:.1}k")
    } else if count < 1_000_000 {
        format!("{}k", (count as f64 / 1_000.0).round() as u64)
    } else if count < 10_000_000 {
        let tenths = (count as f64 / 100_000.0).round() / 10.0;
        format!("{tenths:.1}M")
    } else {
        format!("{}M", (count as f64 / 1_000_000.0).round() as u64)
    }
}

fn format_elapsed_compact(elapsed_seconds: u64) -> String {
    if elapsed_seconds < 60 {
        return format!("{elapsed_seconds}s");
    }
    if elapsed_seconds < 3600 {
        return format!("{}m {:02}s", elapsed_seconds / 60, elapsed_seconds % 60);
    }
    format!(
        "{}h {:02}m {:02}s",
        elapsed_seconds / 3600,
        (elapsed_seconds % 3600) / 60,
        elapsed_seconds % 60
    )
}

fn format_duration_ms(ms: f64) -> String {
    if ms < 1_000.0 {
        format!("{}ms", ms.round() as u64)
    } else if ms < 60_000.0 {
        format!("{:.1}s", ms / 1_000.0)
    } else {
        let secs = (ms / 1_000.0).round() as u64;
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}
