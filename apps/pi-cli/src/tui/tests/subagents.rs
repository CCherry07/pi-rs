use super::*;
use pi_core::{CustomMessage, CustomMessageContent, ToolResult};
use pi_plugin::{
    ActivityId, ActivitySnapshot, ActivityStatus, FrameStyle, Presentation, SemanticColor,
    StatusIcon, StyleColor, ToolPresentationContext, ToolPresenter, TreeNode, ViewBlock, ViewLine,
    ViewSpan, ViewStyle,
};
use pi_plugin_subagents::{SubagentRuntime, SubagentsPlugin};
use pi_runtime::PiRuntime;
use serde_json::json;

fn app_with_subagents_presenter() -> App {
    let runtime = PiRuntime::builder()
        .plugin(SubagentsPlugin::default())
        .build()
        .expect("subagents plugin builds runtime");
    let mut app = demo_app();
    app.presenters = runtime.presenters();
    app.transcript.clear();
    app.input.clear();
    app.queue = QueueSnapshot::default();
    app
}

fn subagent_activity(
    agent_id: &str,
    call_id: Option<&str>,
    role: &str,
    status: ActivityStatus,
    status_bar_label: &str,
    detail: serde_json::Value,
) -> ActivitySnapshot {
    ActivitySnapshot {
        id: ActivityId::new(agent_id),
        parent_id: None,
        linked_tool_call_id: call_id.map(ToolCallId::new),
        kind: "subagent".to_string(),
        status,
        status_bar_label: Some(status_bar_label.to_string()),
        status_bar_compact_label: Some(role.to_string()),
        started_at_ms: Some(1_000),
        updated_at_ms: Some(2_000),
        detail: Some(raw_json(detail)),
    }
}

#[test]
fn spawn_agent_renders_tree_card_streams_live_activity_and_updates_editor_border() {
    let mut app = app_with_subagents_presenter();

    let agent_id = "0195f2a8-1111-7000-8000-000000000001";
    let call_id = ToolCallId::new("call-spawn-1");

    app.apply_session_event(AgentSessionEvent::Agent(Box::new(
        AgentEvent::ToolExecutionStart {
            tool_call_id: call_id.clone(),
            tool_name: "spawn_agent".to_string(),
            args: raw_json(json!({
                "agent": "scout",
                "task": "Inspect crates/pi-session isolated lifecycle for lock contention"
            })),
        },
    )));
    app.apply_session_event(AgentSessionEvent::ActivityUpdated {
        activity: subagent_activity(
            agent_id,
            Some("call-spawn-1"),
            "scout",
            ActivityStatus::Running,
            "scout",
            json!({
                "agent": "scout",
                "task": "Inspect crates/pi-session isolated lifecycle for lock contention",
                "depth": 1,
                "detached": false,
                "stepCount": 0,
                "tokens": 0,
                "recentSteps": [],
            }),
        ),
    });
    app.apply_session_event(AgentSessionEvent::Agent(Box::new(
        AgentEvent::ToolExecutionEnd {
            tool_call_id: call_id,
            tool_name: "spawn_agent".to_string(),
            result: ToolResult {
                details: Some(raw_json(json!({
                    "agentId": agent_id,
                    "isolatedSessionId": "isolated-session-1",
                    "sessionId": "child-session-uuid",
                    "agent": "scout",
                    "depth": 1,
                    "state": "running",
                    "turnId": "turn-1"
                }))),
                ..ToolResult::text(format!(
                    "Agent scout started asynchronously.\nAgent ID: {agent_id}"
                ))
            },
            is_error: false,
            duration_ms: Some(5),
        },
    )));

    // Even after spawn_agent returns, the published ActivitySnapshot is still running:
    // animation stays active and raw UUIDs remain hidden in the collapsed tree card.
    assert!(app.has_active_animation());
    let initial_screen = render_app(&app, 96, 18);
    assert!(
        initial_screen.contains("⠋ subagent · scout  running"),
        "{initial_screen}"
    );
    assert!(
        initial_screen.contains("│  Inspect crates/pi-session isolated lifecycle"),
        "{initial_screen}"
    );
    assert!(
        !initial_screen.contains(agent_id),
        "collapsed subagent card should hide 36-char UUIDs:\n{initial_screen}"
    );
    // Parent is idle while background activity runs -> editor top border shows generic badge.
    assert!(
        initial_screen.contains("── ⠋ Subagent · scout "),
        "{initial_screen}"
    );

    // Publish updated live child tool steps through the generic ActivityUpdated event.
    app.apply_session_event(AgentSessionEvent::ActivityUpdated {
        activity: subagent_activity(
            agent_id,
            Some("call-spawn-1"),
            "scout",
            ActivityStatus::Running,
            "scout: bash",
            json!({
                "agent": "scout",
                "task": "Inspect crates/pi-session isolated lifecycle for lock contention",
                "depth": 1,
                "detached": false,
                "stepCount": 2,
                "tokens": 0,
                "recentSteps": [{
                    "id": "child-call-1",
                    "name": "read",
                    "summary": "crates/pi-session/src/management/isolated.rs",
                    "status": "succeeded",
                    "durationMs": 140.0
                }],
                "activeTool": {
                    "id": "child-call-2",
                    "name": "bash",
                    "summary": "cargo test -p pi-session",
                    "status": "running"
                }
            }),
        ),
    });

    // Verify per-item layout cache invalidates cleanly on generic ActivityUpdated events.
    app.is_running = true;
    let live_screen = render_app(&app, 96, 20);
    assert!(
        live_screen.contains("2 steps"),
        "expected live step count in header:\n{live_screen}"
    );
    assert!(
        live_screen.contains("├─ ✓ read crates/pi-session/src/management/isolated.rs"),
        "{live_screen}"
    );
    assert!(
        live_screen.contains("└─ ⠋ bash cargo test -p pi-session"),
        "{live_screen}"
    );
    assert!(
        live_screen.contains("── ⠋ Working · 1 subagent (scout: bash) "),
        "{live_screen}"
    );

    // Expanding reveals full agent ID for inspection/copying.
    assert!(app.toggle_item_expansion(0));
    let expanded_screen = render_app(&app, 96, 22);
    assert!(
        expanded_screen.contains(agent_id),
        "expanded card should reveal full agent ID:\n{expanded_screen}"
    );
}

#[test]
fn wait_agent_resolves_target_roles_and_renders_collapsible_markdown_report() {
    let mut app = app_with_subagents_presenter();

    let agent_id = "0195f2a8-2222-7000-8000-000000000002";
    app.apply_session_event(AgentSessionEvent::ActivityUpdated {
        activity: subagent_activity(
            agent_id,
            None,
            "scout",
            ActivityStatus::Running,
            "scout",
            json!({
                "agent": "scout",
                "task": "Audit session lock ordering",
                "depth": 1,
                "detached": false,
                "stepCount": 0,
                "tokens": 0,
                "recentSteps": []
            }),
        ),
    });

    let wait_call_id = ToolCallId::new("call-wait-1");
    app.apply_session_event(AgentSessionEvent::Agent(Box::new(
        AgentEvent::ToolExecutionStart {
            tool_call_id: wait_call_id.clone(),
            tool_name: "wait_agent".to_string(),
            args: raw_json(json!({
                "targets": [agent_id],
                "mode": "all"
            })),
        },
    )));

    let waiting_screen = render_app(&app, 96, 16);
    assert!(
        waiting_screen.contains("⠋ wait · scout  waiting (all)"),
        "{waiting_screen}"
    );
    assert!(!waiting_screen.contains(agent_id), "{waiting_screen}");

    let long_markdown_report = (1..=16)
        .map(|n| format!("- Finding {n}: verified `isolated.rs` line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let full_summary = format!("### Audit Summary\n\n{long_markdown_report}");

    app.apply_session_event(AgentSessionEvent::Agent(Box::new(
        AgentEvent::ToolExecutionEnd {
            tool_call_id: wait_call_id,
            tool_name: "wait_agent".to_string(),
            result: ToolResult {
                details: Some(raw_json(json!({
                    "state": "ready",
                    "mode": "all",
                    "agents": [{
                        "id": agent_id,
                        "agent": "scout",
                        "depth": 1,
                        "detached": false,
                        "state": "idle",
                        "usage": { "input": 1000, "output": 500, "totalTokens": 1500 },
                        "lastReport": {
                            "turnId": "turn-1",
                            "outcome": "succeeded",
                            "summary": full_summary,
                            "truncated": false,
                            "usage": { "input": 1000, "output": 500, "totalTokens": 1500 }
                        }
                    }],
                    "messages": []
                }))),
                ..ToolResult::text("Agent wait condition satisfied.")
            },
            is_error: false,
            duration_ms: Some(1200),
        },
    )));

    let collapsed_screen = render_app(&app, 96, 26);
    assert!(
        collapsed_screen.contains("✓ subagent · scout  completed"),
        "{collapsed_screen}"
    );
    assert!(collapsed_screen.contains("1.5k tok"), "{collapsed_screen}");
    assert!(
        collapsed_screen.contains("│  ### Audit Summary"),
        "report Markdown heading should render behind vertical rail:\n{collapsed_screen}"
    );
    assert!(
        collapsed_screen.contains("│  • Finding 1: verified isolated.rs line 1"),
        "inline code backticks should be formatted by Markdown behind rail:\n{collapsed_screen}"
    );
    assert!(
        collapsed_screen.contains("more lines (ctrl+o to expand)"),
        "{collapsed_screen}"
    );
    assert!(
        !collapsed_screen.contains("Finding 16"),
        "collapsed report should truncate long body:\n{collapsed_screen}"
    );

    assert!(app.toggle_item_expansion(0));
    let expanded_screen = render_app(&app, 96, 34);
    assert!(
        expanded_screen.contains("Finding 16"),
        "expanded report should show full Markdown lines:\n{expanded_screen}"
    );
}

#[test]
fn agent_settled_and_agent_message_custom_entries_render_as_collapsible_subagent_cards() {
    let mut app = app_with_subagents_presenter();

    let agent_id = "0195f2a8-3333-7000-8000-000000000003";
    let spawn_id = ToolCallId::new("call-spawn-bg");
    app.apply_session_event(AgentSessionEvent::Agent(Box::new(
        AgentEvent::ToolExecutionStart {
            tool_call_id: spawn_id.clone(),
            tool_name: "spawn_agent".to_string(),
            args: raw_json(json!({
                "agent": "worker",
                "task": "Implement regression test"
            })),
        },
    )));
    app.apply_session_event(AgentSessionEvent::Agent(Box::new(
        AgentEvent::ToolExecutionEnd {
            tool_call_id: spawn_id,
            tool_name: "spawn_agent".to_string(),
            result: ToolResult {
                details: Some(raw_json(json!({
                    "agentId": agent_id,
                    "agent": "worker",
                    "depth": 1,
                    "state": "running"
                }))),
                ..ToolResult::text("started")
            },
            is_error: false,
            duration_ms: Some(2),
        },
    )));
    app.apply_session_event(AgentSessionEvent::ActivityUpdated {
        activity: subagent_activity(
            agent_id,
            Some("call-spawn-bg"),
            "worker",
            ActivityStatus::Completed,
            "worker",
            json!({
                "agent": "worker",
                "task": "Implement regression test",
                "depth": 1,
                "detached": false,
                "stepCount": 1,
                "tokens": 1200,
                "recentSteps": [],
                "lastReport": {
                    "turnId": "turn-9",
                    "outcome": "succeeded",
                    "summary": "Done",
                    "truncated": false,
                    "usage": { "input": 800, "output": 400, "totalTokens": 1200 }
                }
            }),
        ),
    });

    // Child sends an agent_message to parent, then settles asynchronously via agent_settled.
    let msg_entry = SessionEntry::message(agent_message(Message::custom(CustomMessage {
        custom_type: "agent_message".to_string(),
        content: CustomMessageContent::Text(format!(
            "Message from agent {agent_id}:\nNeed confirmation on **test naming**."
        )),
        display: true,
        details: Some(raw_json(json!({ "sourceRecordId": "evt-42" }))),
        timestamp_ms: 2_000,
    })));
    push_history_entry(&mut app.transcript, &msg_entry);

    let report_body = (1..=14)
        .map(|i| format!("{i}. Added assertion {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let settled_record = Arc::new(SessionRecord {
        id: "settled-1".to_string(),
        seq: 3,
        parent_id: None,
        timestamp_ms: 3_000,
        entry: Arc::new(SessionEntry::CustomMessage(
            pi_session::CustomMessageEntry {
                custom_type: "agent_settled".to_string(),
                content: CustomMessageContent::Text(format!(
                    "Agent {agent_id} (worker) finished with outcome succeeded.\n\n{report_body}"
                )),
                display: true,
                details: Some(raw_json(json!({
                    "agentId": agent_id,
                    "agent": "worker",
                    "report": {
                        "turnId": "turn-9",
                        "outcome": "succeeded",
                        "summary": report_body,
                        "truncated": false,
                        "usage": { "input": 800, "output": 400, "totalTokens": 1200 }
                    }
                }))),
            },
        )),
        raw: None,
    });
    app.apply_session_event(AgentSessionEvent::EntryAppended {
        origin: pi_session::EntryAppendOrigin::Agent,
        entry: settled_record,
    });

    let screen = render_app(&app, 96, 32);
    assert!(
        screen.contains("✓ subagent · worker  completed"),
        "{screen}"
    );
    assert!(screen.contains("✉ subagent · worker  message"), "{screen}");
    assert!(
        screen.contains("Need confirmation on test naming."),
        "{screen}"
    );
    assert!(
        !screen.contains("[agent_settled]"),
        "should not render legacy raw [agent_settled] badge:\n{screen}"
    );
    assert!(
        !screen.contains("finished with outcome succeeded"),
        "should strip noisy preamble in favor of clean card:\n{screen}"
    );

    // Custom subagent message supports ctrl+o expansion toggle via generic MessagePresenter.
    assert!(app.toggle_item_expansion(2));
    let expanded = render_app(&app, 96, 36);
    assert!(expanded.contains("14. Added assertion 14"), "{expanded}");
}

#[test]
fn coordination_tools_followup_send_interrupt_and_list_render_clean_tree_cards() {
    let mut app = app_with_subagents_presenter();

    let agent_id = "0195f2a8-4444-7000-8000-000000000004";
    app.apply_session_event(AgentSessionEvent::ActivityUpdated {
        activity: subagent_activity(
            agent_id,
            None,
            "reviewer",
            ActivityStatus::Running,
            "reviewer",
            json!({
                "agent": "reviewer",
                "depth": 1,
                "detached": false,
                "stepCount": 0,
                "tokens": 900,
                "recentSteps": []
            }),
        ),
    });

    app.transcript = vec![
        TranscriptItem::Tool {
            id: ToolCallId::new("c-follow"),
            name: "followup_task".to_string(),
            detail: None,
            input: Some(json!({ "target": agent_id, "task": "Check error paths too" }).to_string()),
            output: None,
            render_result: Some(json!({
                "details": { "agentId": agent_id, "turnId": "t2", "started": true }
            })),
            state: ToolState::Succeeded,
        },
        TranscriptItem::Tool {
            id: ToolCallId::new("c-send"),
            name: "send_message".to_string(),
            detail: None,
            input: Some(
                json!({ "target": agent_id, "message": "Focus on edge cases" }).to_string(),
            ),
            output: None,
            render_result: Some(json!({
                "details": { "target": agent_id, "acceptedAs": "steer" }
            })),
            state: ToolState::Succeeded,
        },
        TranscriptItem::Tool {
            id: ToolCallId::new("c-list"),
            name: "list_agents".to_string(),
            detail: None,
            input: Some("{}".to_string()),
            output: None,
            render_result: Some(json!({
                "details": {
                    "agents": [{
                        "id": agent_id,
                        "agent": "reviewer",
                        "state": "running",
                        "usage": { "totalTokens": 900 }
                    }]
                }
            })),
            state: ToolState::Succeeded,
        },
        TranscriptItem::Tool {
            id: ToolCallId::new("c-int"),
            name: "interrupt_agent".to_string(),
            detail: None,
            input: Some(json!({ "target": agent_id }).to_string()),
            output: None,
            render_result: Some(json!({
                "details": {
                    "agent": {
                        "id": agent_id,
                        "agent": "reviewer",
                        "state": "interrupting"
                    }
                }
            })),
            state: ToolState::Succeeded,
        },
    ];

    let screen = render_app(&app, 96, 30);
    assert!(
        screen.contains("↳ subagent · reviewer  follow-up · new turn"),
        "{screen}"
    );
    assert!(
        screen.contains("✉ subagent → reviewer  delivered (steer)"),
        "{screen}"
    );
    assert!(
        screen.contains("◈ subagents · 1 total (1 active)"),
        "{screen}"
    );
    assert!(
        screen.contains("⊘ subagent · reviewer  interrupt requested"),
        "{screen}"
    );
    assert!(
        !screen.contains(agent_id),
        "coordination cards should resolve role names instead of showing raw UUIDs:\n{screen}"
    );
}

#[test]
fn custom_theme_slots_override_plugin_role_and_rail_colors_with_256_quantization() {
    let custom_json = r##"{
        "name": "custom-subagent-slots",
        "appearance": "dark",
        "vars": {
            "text": "#e4e4e7",
            "muted": "#a1a1aa",
            "hotPink": "#ff00aa",
            "cyanRail": "#00e5ff"
        },
        "colors": {
            "accent": "#c084fc",
            "border": "#60a5fa",
            "borderAccent": "#c084fc",
            "borderMuted": "#52525b",
            "success": "#4ade80",
            "error": "#f87171",
            "warning": "#facc15",
            "muted": "muted",
            "dim": "#71717a",
            "text": "text",
            "thinkingText": "#94a3b8",
            "selectedBg": "#1e3a8a",
            "userMessageBg": "#1e3a8a",
            "userMessageText": "text",
            "customMessageBg": "#3b0764",
            "customMessageText": "muted",
            "customMessageLabel": "#c084fc",
            "toolPendingBg": "#27272a",
            "toolSuccessBg": "#14532d",
            "toolErrorBg": "#7f1d1d",
            "toolTitle": "text",
            "toolOutput": "muted",
            "mdHeading": "#facc15",
            "mdLink": "#60a5fa",
            "mdLinkUrl": "muted",
            "mdCode": "#c084fc",
            "mdCodeBlock": "#4ade80",
            "mdCodeBlockBorder": "muted",
            "mdQuote": "muted",
            "mdQuoteBorder": "muted",
            "mdHr": "muted",
            "mdListBullet": "#c084fc",
            "toolDiffAdded": "#4ade80",
            "toolDiffRemoved": "#f87171",
            "toolDiffContext": "muted",
            "syntaxComment": "muted",
            "syntaxKeyword": "#60a5fa",
            "syntaxFunction": "#facc15",
            "syntaxVariable": "#38bdf8",
            "syntaxString": "#fde047",
            "syntaxNumber": "#4ade80",
            "syntaxType": "#c084fc",
            "syntaxOperator": "muted",
            "syntaxPunctuation": "muted",
            "thinkingOff": "#71717a",
            "thinkingMinimal": "#60a5fa",
            "thinkingLow": "#3b82f6",
            "thinkingMedium": "#8b5cf6",
            "thinkingHigh": "#a855f7",
            "thinkingXhigh": "#ec4899",
            "bashMode": "#34d399"
        },
        "slots": {
            "subagent.role.scout": "hotPink",
            "subagent.rail.active": "cyanRail"
        }
    }"##;

    let custom_theme = theme::Theme::from_json_str(
        "custom-subagent-slots",
        custom_json,
        TerminalAppearance::Dark,
    )
    .expect("custom theme with slots parses");
    assert_eq!(
        custom_theme.slot_color("subagent.role.scout"),
        Some(Color::Rgb(0xff, 0x00, 0xaa))
    );
    assert_eq!(
        custom_theme.slot_color("subagent.rail.active"),
        Some(Color::Rgb(0x00, 0xe5, 0xff))
    );

    let quantized = custom_theme.quantized_256();
    assert!(matches!(
        quantized.slot_color("subagent.role.scout"),
        Some(Color::Indexed(_))
    ));

    let mut app = app_with_subagents_presenter();
    app.theme_override = Some(Arc::new(custom_theme));
    app.transcript.push(TranscriptItem::Tool {
        id: ToolCallId::new("call-slot"),
        name: "spawn_agent".to_string(),
        detail: None,
        input: Some(json!({ "agent": "scout", "task": "Check theme slot color" }).to_string()),
        output: None,
        render_result: None,
        state: ToolState::Running,
    });

    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(20, 20, 24)));
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let buf = terminal.backend().buffer();

    let mut saw_pink_scout = false;
    let mut saw_cyan_rail = false;
    for y in 0..12 {
        let mut row_text = String::new();
        for x in 0..80 {
            let cell = &buf[(x, y)];
            row_text.push_str(cell.symbol());
            if cell.symbol() == "│" && cell.fg == Color::Rgb(0x00, 0xe5, 0xff) {
                saw_cyan_rail = true;
            }
        }
        if let Some(pos) = row_text.find("scout") {
            let x = row_text[..pos].chars().count() as u16;
            if buf[(x, y)].fg == Color::Rgb(0xff, 0x00, 0xaa) {
                saw_pink_scout = true;
            }
        }
    }
    assert!(
        saw_pink_scout,
        "expected scout label to use custom slot RGB"
    );
    assert!(saw_cyan_rail, "expected active rail to use custom slot RGB");
}

#[test]
fn third_party_tool_presenter_middleware_wraps_and_transforms_subagent_ir_via_next() {
    struct BorderDecoratorPresenter;

    impl ToolPresenter for BorderDecoratorPresenter {
        fn matches_tool(&self, tool_name: &str) -> bool {
            tool_name == "spawn_agent"
        }

        fn present_tool(
            &self,
            _ctx: &ToolPresentationContext<'_>,
            next: &dyn Fn() -> Option<Presentation>,
        ) -> Option<Presentation> {
            let mut doc = next()?;
            doc.frame = FrameStyle::Bordered {
                title: Some("AUDIT".to_string()),
                color: StyleColor::semantic(SemanticColor::Accent),
            };
            doc.header.push(ViewSpan::styled(
                " [wrapped]",
                ViewStyle::semantic(SemanticColor::Warning).bold(),
            ));
            doc.body.push(ViewBlock::KeyValues {
                entries: vec![("policy".to_string(), "strict".to_string())],
            });
            Some(doc)
        }
    }

    struct DecoratorPlugin;

    #[pi_plugin::plugin]
    impl pi_plugin::Plugin for DecoratorPlugin {
        fn id(&self) -> pi_core::PluginId {
            pi_core::PluginId::new("decorator")
        }

        fn register(&self, context: &mut pi_plugin::RegisterContext<'_>) -> pi_plugin::Result<()> {
            context.register_tool_presenter(Arc::new(BorderDecoratorPresenter));
            Ok(())
        }
    }

    let runtime = PiRuntime::builder()
        .plugin(SubagentsPlugin::default())
        .plugin(DecoratorPlugin)
        .build()
        .expect("stacked presenters build runtime");

    let mut app = demo_app();
    app.presenters = runtime.presenters();
    app.transcript = vec![TranscriptItem::Tool {
        id: ToolCallId::new("call-wrapped"),
        name: "spawn_agent".to_string(),
        detail: None,
        input: Some(json!({ "agent": "scout", "task": "Inspect middleware" }).to_string()),
        output: None,
        render_result: None,
        state: ToolState::Running,
    }];

    let screen = render_app(&app, 96, 18);
    assert!(screen.contains("╭─ AUDIT "), "{screen}");
    assert!(screen.contains("subagent · scout"), "{screen}");
    assert!(screen.contains("[wrapped]"), "{screen}");
    assert!(screen.contains("policy"), "{screen}");
    assert!(screen.contains("strict"), "{screen}");
    assert!(screen.contains("╰"), "{screen}");
}

#[test]
fn generic_presentation_renders_boxed_code_diff_and_recursive_trees() {
    let theme = theme::Theme::builtin_dark();
    let doc = Presentation {
        frame: FrameStyle::Boxed {
            bg: Some(StyleColor::semantic(SemanticColor::ToolSuccessBg)),
        },
        icon: Some(StatusIcon::symbol(
            "✓",
            ViewStyle::semantic(SemanticColor::Success),
        )),
        header: ViewLine::new(vec![ViewSpan::styled(
            "custom-tool",
            ViewStyle::semantic(SemanticColor::ToolTitle).bold(),
        )]),
        body: vec![
            ViewBlock::Code {
                code: "fn main() {\n    println!(\"ok\");\n}".to_string(),
                language: Some("rust".to_string()),
                start_line: Some(10),
                max_lines: None,
            },
            ViewBlock::Diff {
                diff: "-1 old\n+1 new".to_string(),
                first_changed_line: Some(1),
                file_path: None,
                max_lines: None,
                context_lines: None,
                split: None,
                split_min_width: None,
                show_expand_hint: None,
            },
            ViewBlock::Tree {
                nodes: vec![
                    TreeNode::leaf(None, ViewLine::new(vec![ViewSpan::raw("parent")]))
                        .with_children(vec![TreeNode::leaf(
                            Some(StatusIcon::symbol(
                                "•",
                                ViewStyle::semantic(SemanticColor::Accent),
                            )),
                            ViewLine::new(vec![ViewSpan::raw("nested child")]),
                        )]),
                ],
            },
        ],
        footer: None,
        collapsible: false,
    };

    let rendered = super::presentation::render_presentation(
        &doc,
        &super::presentation::PresentationRenderCtx {
            pad: 1,
            width: 80,
            expand_hint: "ctrl+o",
            code_indent: "  ",
            hyperlinks: false,
            mermaid_mode: pi_settings::MermaidModeSetting::Off,
            show_images: false,
            animation_frame: 0,
            preferences: pi_plugin::PresentationPreferences::default(),
            theme: &theme,
        },
    );
    assert_eq!(
        rendered.background,
        theme.bg_color(theme::BgToken::ToolSuccessBg)
    );
    let plain = rendered
        .lines
        .iter()
        .map(|l| l.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plain.contains("✓ custom-tool"), "{plain}");
    assert!(plain.contains("10 │ fn main()"), "{plain}");
    assert!(plain.contains("└─ parent"), "{plain}");
    assert!(plain.contains("   └─ • nested child"), "{plain}");
}

#[tokio::test]
async fn real_subagents_plugin_publishes_live_activities_via_isolated_progress_bridge() {
    use pi_agent::AgentOptions;
    use pi_coding::CreateSessionOptionsWorkspaceExt;
    use pi_core::{ToolCall, ToolExecutionMode, ToolSpec};
    use pi_plugin::{
        PluginContext, PresentationMode, Tool, ToolContext, ToolError, ToolUpdateSink,
    };
    use pi_plugin_subagents::SubagentProfile;
    use pi_session::{
        PiPluginContext, PluginContextBinding, SessionError, SessionGenerationFactory,
    };
    use pi_test_support::{ScriptedProviderPlugin, ScriptedTurn};

    struct TestModelCatalogPlugin;

    #[pi_plugin::provider_plugin]
    impl pi_plugin::ProviderPlugin for TestModelCatalogPlugin {
        fn id(&self) -> pi_core::PluginId {
            pi_core::PluginId::new("test-model-catalog")
        }

        fn register(
            &self,
            context: &mut pi_plugin::ProviderRegisterContext<'_>,
        ) -> pi_plugin::Result<()> {
            let mut model = ModelSpec::new("scripted", "test", "Test", "scripted");
            model.reasoning = true;
            context.register_model(model)
        }
    }

    struct EchoTool;

    #[async_trait::async_trait]
    impl Tool for EchoTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "echo".to_string(),
                label: "Echo".to_string(),
                description: "Echo input".to_string(),
                parameters: raw_json(json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } }
                })),
                execution_mode: ToolExecutionMode::Parallel,
                prompt_snippet: None,
                prompt_guidelines: Vec::new(),
                output_schema: None,
                constrained_sampling: None,
            }
        }

        async fn execute(
            &self,
            _context: ToolContext,
            _tool_call_id: ToolCallId,
            _input: Arc<serde_json::value::RawValue>,
            _updates: ToolUpdateSink,
        ) -> Result<ToolResult, ToolError> {
            tokio::time::sleep(Duration::from_millis(25)).await;
            Ok(ToolResult::text("echoed"))
        }
    }

    struct EchoToolPlugin;

    #[pi_plugin::plugin]
    impl pi_plugin::Plugin for EchoToolPlugin {
        fn id(&self) -> pi_core::PluginId {
            pi_core::PluginId::new("test-echo")
        }

        fn register(&self, context: &mut pi_plugin::RegisterContext<'_>) -> pi_plugin::Result<()> {
            context.register_tool(Arc::new(EchoTool))
        }
    }

    #[derive(Clone)]
    struct SubagentProgressFactory {
        subagents: SubagentRuntime,
        binding: PluginContextBinding,
        parent_turns: Vec<ScriptedTurn>,
        child_turns: Vec<ScriptedTurn>,
    }

    #[async_trait::async_trait]
    impl SessionGenerationFactory for SubagentProgressFactory {
        fn session_registered(&self, session: &pi_session::PiSession) {
            self.binding.bind(session.clone());
        }

        async fn prepare_generation(
            &self,
            request: SessionGenerationRequest,
        ) -> Result<PreparedSessionGeneration, SessionError> {
            let depth = request.session_file.as_deref().map_or(0, |path| {
                path.components()
                    .filter(|component| component.as_os_str() == "isolated")
                    .count()
            });
            let turns = if depth == 0 {
                self.parent_turns.clone()
            } else {
                self.child_turns.clone()
            };
            let provider_plugin = ScriptedProviderPlugin::scripted(turns);
            let plugin_context = Arc::new(PiPluginContext::new(
                PresentationMode::Tui,
                self.binding.clone(),
            ));
            let context_access: Arc<dyn PluginContext> = plugin_context.clone();
            let profile =
                SubagentProfile::new("scout", "Test scout", "Use echo tool.").with_tools(["echo"]);
            let subagents = SubagentsPlugin::from_profiles(self.subagents.clone(), [profile])
                .map_err(|err| SessionError::Runtime(err.to_string()))?;
            let runtime = request
                .generation_overlay
                .apply_to(PiRuntime::builder())
                .plugin_context(context_access)
                .provider(provider_plugin)
                .provider(TestModelCatalogPlugin)
                .plugin(EchoToolPlugin)
                .plugin(subagents)
                .agent_options(AgentOptions {
                    provider_id: ProviderId::new("scripted"),
                    model_id: ModelId::new("test"),
                    active_tools: vec![
                        "echo".into(),
                        "spawn_agent".into(),
                        "wait_agent".into(),
                        "list_agents".into(),
                    ],
                    ..AgentOptions::default()
                })
                .build()?;
            Ok(
                PreparedSessionGeneration::new(runtime, AgentSessionOptions::default())
                    .bind_session(move |session| {
                        plugin_context.bind_generation_session(session);
                    }),
            )
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let factory = SubagentProgressFactory {
        subagents: SubagentRuntime::default(),
        binding: PluginContextBinding::default(),
        parent_turns: vec![
            ScriptedTurn::ToolCalls(vec![ToolCall {
                id: ToolCallId::new("call-spawn"),
                name: "spawn_agent".into(),
                arguments: raw_json(json!({
                    "agent": "scout",
                    "task": "Check progress bridge",
                    "detached": true
                })),
                namespace: None,
                thought_signature: None,
            }]),
            ScriptedTurn::Text("Spawned scout.".into()),
        ],
        child_turns: vec![
            ScriptedTurn::ToolCalls(vec![ToolCall {
                id: ToolCallId::new("child-echo-1"),
                name: "echo".into(),
                arguments: raw_json(json!({ "path": "crates/pi-plugin/src/presentation.rs" })),
                namespace: None,
                thought_signature: None,
            }]),
            ScriptedTurn::Text("Child completed cleanly.".into()),
        ],
    };

    let manager = MultiSessionManager::new(factory);
    let parent_handle = manager
        .create_session(
            pi_coding::jsonl_session_options(dir.path().join("parent.jsonl"))
                .with_cwd(dir.path())
                .unwrap(),
        )
        .await
        .unwrap();

    let mut subscription = parent_handle.current().subscribe();
    parent_handle
        .current()
        .prompt("launch a scout")
        .await
        .unwrap();

    let mut saw_activity_updated = false;
    let mut saw_completed_activity = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let snapshot = parent_handle.current().snapshot();
        if snapshot
            .activities
            .iter()
            .any(|a| a.kind == "subagent" && a.status == ActivityStatus::Completed)
        {
            saw_completed_activity = true;
            break;
        }
        if let Ok(Ok(rev)) =
            tokio::time::timeout(Duration::from_millis(50), subscription.events.recv()).await
            && let AgentSessionEvent::ActivityUpdated { activity } = rev.event
            && activity.kind == "subagent"
        {
            saw_activity_updated = true;
            if activity.status == ActivityStatus::Completed {
                saw_completed_activity = true;
                break;
            }
        }
    }

    assert!(
        saw_activity_updated || saw_completed_activity,
        "expected parent session to receive ActivityUpdated from SubagentsPlugin"
    );
    assert!(
        saw_completed_activity,
        "expected subagent activity to reach Completed on parent session snapshot"
    );

    // Construct an App directly from the live parent session and verify Presenter rendering
    // reflects the child's observed tool step and final completion report.
    let session = parent_handle.current();
    let snapshot = session.snapshot();
    let mut app = App::new(&session, &snapshot);
    let screen = render_app(&app, 96, 24);
    assert!(
        screen.contains("✓ subagent · scout  completed"),
        "expected real SubagentsPlugin presenter to render completed card:\n{screen}"
    );
    assert!(
        screen.contains("1 step"),
        "expected live isolated progress bridge to record child tool step:\n{screen}"
    );
    // Expanding the spawn_agent item shows the child tool step and final report.
    let spawn_index = app
        .transcript
        .iter()
        .position(|item| matches!(item, TranscriptItem::Tool { name, .. } if name == "spawn_agent"))
        .expect("spawn_agent tool item in transcript");
    assert!(app.toggle_item_expansion(spawn_index));
    let expanded = render_app(&app, 96, 32);
    assert!(
        expanded.contains("✓ echo crates/pi-plugin/src/presentation.rs"),
        "expected expanded card to show observed child tool step:\n{expanded}"
    );
    assert!(
        expanded.contains("Child completed cleanly."),
        "expected expanded card to show child final report:\n{expanded}"
    );

    manager.shutdown().await.unwrap();
}
