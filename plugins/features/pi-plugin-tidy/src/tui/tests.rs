//! Self-contained Ratatui parity test suite for `pi-plugin-tidy` against a mock [`TuiHost`]
//! and [`Buffer`].

use std::sync::Arc;

use pi_core::{PluginId, ToolCallId};
use pi_plugin::ratatui::buffer::Buffer;
use pi_plugin::ratatui::layout::Rect;
use pi_plugin::ratatui::text::{Line, Span};
use pi_plugin::ratatui::{
    DefaultTuiTheme, DiffRenderRequest, MarkdownContext, MarkdownOpts, RenderedBlock, RenderedView,
    ThemeToken, TranscriptAssistantSegment, TranscriptEntry, TranscriptEntryKind,
    TranscriptEntryMeta, TranscriptLayout, TranscriptShellState, TranscriptToolState, TuiCopyRange,
    TuiEffect, TuiHost, TuiKeyCode, TuiKeyEvent, TuiLayoutEnv, TuiLifecycleEvent, TuiOverlay,
    TuiOverlayLauncher, TuiOverlayUpdate, TuiRegistry, TuiRegistryBuilder, TuiSpotEvent,
    TuiSpotKey, TuiTheme,
};
use pi_plugin::{
    EmptyActivityLookup, Environment, Plugin, PrepareContext, PresentationDensity,
    PresentationIconSet, RegistriesBuilder,
};
use serde_json::json;

use crate::TidyPlugin;
use crate::config::{
    TidyAlign, TidyCollapseTurns, TidyConfig, TidyConfigPatch, TidyHeaderStyle, TidyStyle,
    TidySurfaceStyle,
};
use crate::tui::chrome::{ACTION_COPY_CHIP, ACTION_GROUP_HEADER, ACTION_NESTED_FOLD_ROW};
use crate::tui::settings_overlay::TidySettingsOverlay;
use crate::tui::turns::TURN_ENTRY_TYPE;

struct MockHost {
    theme: DefaultTuiTheme,
    registry: Arc<TuiRegistry>,
    entries: Vec<TranscriptEntry>,
    env_ref: Environment,
    hovered: Option<TuiSpotKey>,
    now_ms: i64,
    is_running: bool,
    width: usize,
    pad: usize,
}

impl MockHost {
    fn new(registry: Arc<TuiRegistry>, entries: Vec<TranscriptEntry>) -> Self {
        Self {
            theme: DefaultTuiTheme::default(),
            registry,
            entries,
            env_ref: Environment::default(),
            hovered: None,
            now_ms: 1_700_000_000_000,
            is_running: false,
            width: 80,
            pad: 1,
        }
    }

    fn layout_env(&self) -> TuiLayoutEnv<'_> {
        TuiLayoutEnv {
            width: self.width,
            pad: self.pad,
            tools_expanded: false,
            hide_thinking: false,
            is_running: self.is_running,
            animation_frame: 0,
            now_ms: self.now_ms,
            hovered_spot: self.hovered.clone(),
            activities: &EmptyActivityLookup,
            density: PresentationDensity::Comfortable,
            icon_set: PresentationIconSet::Unicode,
            active_provider: "anthropic",
            active_model: "claude-sonnet-4",
            expand_hint: "ctrl+o",
            code_block_indent: "  ",
            hyperlinks: false,
            show_images: false,
            cwd: "/workspace",
            env: &self.env_ref,
        }
    }

    fn run_layout(&self) -> TranscriptLayout {
        let env = self.layout_env();
        let stock = |entries: &[TranscriptEntry], _env: &TuiLayoutEnv<'_>, host: &dyn TuiHost| {
            let blocks = entries
                .iter()
                .filter_map(|e| host.render_entry_default(e.index, self.width))
                .collect();
            TranscriptLayout {
                blocks,
                next_repaint_in_ms: None,
            }
        };
        self.registry
            .run_transcript_middleware(&self.entries, &env, self, &stock)
    }
}

impl TuiHost for MockHost {
    fn theme(&self) -> &dyn TuiTheme {
        &self.theme
    }

    fn render_entry_default(&self, index: usize, width: usize) -> Option<RenderedBlock> {
        let entry = self.entries.get(index)?;
        let env = self.layout_env();
        match &entry.kind {
            TranscriptEntryKind::Tool { name, expanded, .. } => {
                let stock = |e: &TranscriptEntry,
                             _w: usize,
                             _exp: bool,
                             _unframed: bool,
                             _env: &TuiLayoutEnv<'_>,
                             _host: &dyn TuiHost| {
                    let TranscriptEntryKind::Tool { name, output, .. } = &e.kind else {
                        return None;
                    };
                    let mut lines = vec![Line::from(format!("stock:{name}"))];
                    if let Some(out) = output {
                        lines.push(Line::from(out.clone()));
                    }
                    Some(RenderedView::from_lines(lines))
                };
                let view = self
                    .registry
                    .render_tool_widget(entry, name, width, *expanded, false, &env, self, &stock)?;
                Some(RenderedBlock::from_view(Some(index), view))
            }
            TranscriptEntryKind::Custom {
                fallback,
                is_message: true,
                ..
            } => {
                let stock = |_e: &TranscriptEntry,
                             _w: usize,
                             _env: &TuiLayoutEnv<'_>,
                             _host: &dyn TuiHost| {
                    Some(RenderedView::from_lines(vec![Line::from(fallback.clone())]))
                };
                let view = self
                    .registry
                    .render_message_widget(entry, width, &env, self, &stock)?;
                Some(RenderedBlock::from_view(Some(index), view))
            }
            TranscriptEntryKind::User { text } | TranscriptEntryKind::Notice { text } => {
                Some(RenderedBlock::from_view(
                    Some(index),
                    RenderedView::from_lines(vec![Line::from(text.clone())]),
                ))
            }
            TranscriptEntryKind::Assistant { text, .. } => Some(RenderedBlock::from_view(
                Some(index),
                RenderedView::from_lines(vec![Line::from(text.clone())]),
            )),
            _ => None,
        }
    }

    fn render_tool_body(
        &self,
        index: usize,
        width: usize,
        expanded: bool,
        unframed: bool,
    ) -> Option<RenderedView> {
        let entry = self.entries.get(index)?;
        let TranscriptEntryKind::Tool { name, .. } = &entry.kind else {
            return None;
        };
        let env = self.layout_env();
        let stock = |e: &TranscriptEntry,
                     _w: usize,
                     _exp: bool,
                     _unframed: bool,
                     _env: &TuiLayoutEnv<'_>,
                     _host: &dyn TuiHost| {
            let TranscriptEntryKind::Tool { name, output, .. } = &e.kind else {
                return None;
            };
            let mut lines = vec![Line::from(format!("stock:{name}"))];
            if let Some(out) = output {
                lines.push(Line::from(out.clone()));
            }
            Some(RenderedView::from_lines(lines))
        };
        self.registry
            .render_tool_widget(entry, name, width, expanded, unframed, &env, self, &stock)
    }

    fn render_markdown(&self, source: &str, opts: MarkdownOpts<'_>) -> RenderedView {
        let mut owned = None;
        let ctx_base = MarkdownContext {
            width: opts.width,
            code_block_indent: opts.code_block_indent,
            chip_prefix: opts.chip_prefix.unwrap_or("md"),
            block_index: 0,
            nested: false,
            hovered_spot: self.hovered.as_ref(),
            theme: &self.theme,
        };
        if opts.run_middleware
            && let Some(rewritten) = self.registry.preprocess_markdown(source, &ctx_base)
        {
            owned = Some(rewritten);
        }
        let text = owned.as_deref().unwrap_or(source);
        let style = opts
            .default_style
            .unwrap_or_else(|| self.theme.fg(ThemeToken::Text));
        let mut lines = Vec::new();
        let mut spots = Vec::new();
        let mut in_fence: Option<(String, Vec<String>)> = None;
        let mut code_idx = 0usize;
        let mut quote_idx = 0usize;

        for raw in text.split('\n') {
            if let Some((lang, mut body)) = in_fence.take() {
                if raw.trim_start().starts_with("```") {
                    let code = body.join("\n");
                    let ctx = MarkdownContext {
                        block_index: code_idx,
                        ..ctx_base
                    };
                    code_idx += 1;
                    if opts.run_middleware
                        && let Some(view) = self
                            .registry
                            .render_markdown_code_block(&lang, &code, &ctx, self)
                    {
                        let base = lines.len();
                        for mut s in view.spots {
                            s.line += base;
                            spots.push(s);
                        }
                        lines.extend(view.lines);
                    } else {
                        lines.push(Line::from(format!("```{lang}")));
                        for l in code.lines() {
                            lines.push(Line::from(l.to_string()));
                        }
                        lines.push(Line::from("```"));
                    }
                } else {
                    body.push(raw.to_string());
                    in_fence = Some((lang, body));
                }
                continue;
            }
            if let Some(rest) = raw.trim_start().strip_prefix("```") {
                in_fence = Some((rest.trim().to_string(), Vec::new()));
                continue;
            }
            if let Some(q) = raw.strip_prefix("> ") {
                let ctx = MarkdownContext {
                    block_index: quote_idx,
                    ..ctx_base
                };
                quote_idx += 1;
                let base_view = RenderedView::from_lines(vec![Line::from(vec![
                    Span::styled("│ ", self.theme.fg(ThemeToken::MdQuoteBorder)),
                    Span::styled(q.to_string(), self.theme.fg(ThemeToken::MdQuote)),
                ])]);
                let decorated = if opts.run_middleware {
                    self.registry
                        .decorate_markdown_blockquote(raw, base_view, &ctx, self)
                } else {
                    base_view
                };
                let base = lines.len();
                for mut s in decorated.spots {
                    s.line += base;
                    spots.push(s);
                }
                lines.extend(decorated.lines);
                continue;
            }
            let spans = if opts.run_middleware {
                self.registry.transform_markdown_inline(
                    vec![Span::styled(raw.to_string(), style)],
                    &ctx_base,
                )
            } else {
                vec![Span::styled(raw.to_string(), style)]
            };
            lines.push(Line::from(spans));
        }
        if opts.padding_x > 0 {
            let pad = " ".repeat(opts.padding_x);
            for line in &mut lines {
                line.spans.insert(0, Span::raw(pad.clone()));
            }
            for s in &mut spots {
                s.col_start += opts.padding_x;
                s.col_end += opts.padding_x;
            }
        }
        RenderedView {
            lines,
            spots,
            background_spans: Vec::new(),
            host_attachments: None,
        }
    }

    fn render_diff(&self, req: DiffRenderRequest<'_>) -> Option<Vec<Line<'static>>> {
        let mut out: Vec<Line<'static>> = req
            .diff
            .lines()
            .map(|l| {
                Line::from(Span::raw(if req.split {
                    format!("SPLIT|{l}")
                } else {
                    l.to_string()
                }))
            })
            .collect();
        if let Some(max) = req.max_lines
            && max > 0
            && out.len() > max
        {
            out.truncate(max);
        }
        Some(out)
    }

    fn highlight_code(&self, _lang: &str, source: &str) -> Vec<Line<'static>> {
        source
            .split('\n')
            .map(|l| {
                Line::from(Span::styled(
                    l.to_string(),
                    self.theme.fg(ThemeToken::MdCodeBlock),
                ))
            })
            .collect()
    }

    fn render_latex(&self, source: &str, _render_math: bool, _width: usize) -> Vec<Line<'static>> {
        source
            .lines()
            .map(|l| Line::from(format!("TEX:{l}")))
            .collect()
    }
}

fn build_tidy_registry(config: TidyConfig) -> (TidyPlugin, Arc<TuiRegistry>) {
    let plugin = TidyPlugin::new(config);
    let mut tui_builder = TuiRegistryBuilder::new();
    tui_builder
        .register_plugin(
            PluginId::new("tidy"),
            &plugin,
            TuiOverlayLauncher::unavailable(),
        )
        .unwrap();
    let mut regs = RegistriesBuilder::new();
    tui_builder.install_into(&mut regs);
    let frozen = regs.freeze();
    (plugin, frozen.tui_registry())
}

fn layout_text(layout: &TranscriptLayout) -> String {
    layout
        .blocks
        .iter()
        .flat_map(|b| b.lines.iter().map(Line::to_string))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn tidy_tool_renderer_wraps_builtin_mcp_and_nested_calls_with_collapsible_sections() {
    let (_plugin, reg) = build_tidy_registry(TidyConfig {
        style: TidyStyle::Frame,
        group_tools: false,
        collapse_turns: TidyCollapseTurns::Off,
        ..TidyConfig::default()
    });
    let entries = vec![
        TranscriptEntry {
            index: 0,
            kind: TranscriptEntryKind::Tool {
                id: ToolCallId::new("c-bash"),
                name: "bash".into(),
                detail: None,
                input: Some(json!({"command": "cargo test"}).to_string()),
                output: Some("ok\n".into()),
                render_result: Some(json!({"durationMs": 250.0})),
                state: TranscriptToolState::Succeeded,
                started_elapsed_ms: None,
                expanded: false,
                preview_diff: None,
                has_extension_override: false,
            },
            meta: TranscriptEntryMeta::default(),
        },
        TranscriptEntry {
            index: 1,
            kind: TranscriptEntryKind::Tool {
                id: ToolCallId::new("c-code"),
                name: "codemode".into(),
                detail: None,
                input: Some(json!({"code": "const x = 1;\nreturn x;"}).to_string()),
                output: Some("done".into()),
                render_result: Some(json!({
                    "content": [{"type": "text", "text": "done"}],
                    "details": {
                        "calls": [
                            {"id": "n1", "name": "read", "status": "ok", "durationMs": 5.0, "args": {"path": "src/lib.rs"}}
                        ]
                    }
                })),
                state: TranscriptToolState::Succeeded,
                started_elapsed_ms: None,
                expanded: false,
                preview_diff: None,
                has_extension_override: false,
            },
            meta: TranscriptEntryMeta::default(),
        },
    ];
    let host = MockHost::new(Arc::clone(&reg), entries);
    let layout = host.run_layout();
    let text = layout_text(&layout);
    assert!(text.contains("╭─"), "{text}");
    assert!(text.contains("bash"), "{text}");
    assert!(text.contains("250ms"), "{text}");
    assert!(text.contains("codemode"), "{text}");
    assert!(text.contains("script"), "{text}");
    assert!(
        !text.contains("const x = 1;"),
        "script starts collapsed:\n{text}"
    );

    // Click the nested `script` fold spot to expand the script body.
    let script_spot = layout
        .blocks
        .iter()
        .flat_map(|b| b.spots.iter())
        .find(|s| s.action_id == ACTION_NESTED_FOLD_ROW && s.payload.ends_with("\nscript"))
        .expect("script fold spot")
        .clone();
    let env = host.layout_env();
    let eff = reg.dispatch_spot_event(&script_spot, TuiSpotEvent::Click, &host.entries, &env);
    assert_eq!(eff, TuiEffect::Handled);

    let after = layout_text(&host.run_layout());
    assert!(after.contains("const x = 1;"), "script expanded:\n{after}");
}

#[test]
fn tidy_user_message_hugs_aligns_copy_chip_and_skill_unifies() {
    let (_plugin, reg) = build_tidy_registry(TidyConfig {
        style: TidyStyle::Frame,
        user_message_align: TidyAlign::Right,
        user_message_fill: false,
        collapse_turns: TidyCollapseTurns::Off,
        ..TidyConfig::default()
    });
    let entries = vec![
        TranscriptEntry {
            index: 0,
            kind: TranscriptEntryKind::User {
                text: "hello".into(),
            },
            meta: TranscriptEntryMeta {
                timestamp_ms: Some(1_700_000_000_000),
                ..Default::default()
            },
        },
        TranscriptEntry {
            index: 1,
            kind: TranscriptEntryKind::SkillInvocation {
                name: "review".into(),
                content: "Review body".into(),
            },
            meta: TranscriptEntryMeta {
                skill_has_trailing_user: true,
                expanded: false,
                ..Default::default()
            },
        },
        TranscriptEntry {
            index: 2,
            kind: TranscriptEntryKind::User {
                text: "check diff".into(),
            },
            meta: TranscriptEntryMeta::default(),
        },
    ];
    let host = MockHost::new(Arc::clone(&reg), entries);
    let layout = host.run_layout();
    // Trailing user message was adopted into SkillInvocation -> 2 blocks total, not 3.
    assert_eq!(layout.blocks.len(), 2);
    let text = layout_text(&layout);
    assert!(text.contains("/skill:review ▸"), "{text}");
    assert!(text.contains("check diff"), "{text}");
    assert!(!text.contains("Review body"), "{text}");

    // Clicking the user copy chip returns CopyToClipboard and flashes copied state.
    let copy_spot = layout.blocks[0]
        .spots
        .iter()
        .find(|s| s.action_id == ACTION_COPY_CHIP)
        .expect("user copy chip")
        .clone();
    let env = host.layout_env();
    let eff = reg.dispatch_spot_event(&copy_spot, TuiSpotEvent::Click, &host.entries, &env);
    assert!(matches!(
        eff,
        TuiEffect::CopyToClipboard { ref text, .. } if text == "hello"
    ));
    let after = host.run_layout();
    assert!(
        after.next_repaint_in_ms.is_some(),
        "copied flash schedules repaint timer"
    );
}

#[test]
fn tidy_dedupes_repeated_errors_and_frames_shell_and_summaries() {
    let (_plugin, reg) = build_tidy_registry(TidyConfig {
        style: TidyStyle::Frame,
        collapse_turns: TidyCollapseTurns::Off,
        ..TidyConfig::default()
    });
    let entries = vec![
        TranscriptEntry {
            index: 0,
            kind: TranscriptEntryKind::Notice {
                text: "Error: 429 rate limited".into(),
            },
            meta: TranscriptEntryMeta {
                is_error: true,
                ..Default::default()
            },
        },
        TranscriptEntry {
            index: 1,
            kind: TranscriptEntryKind::Notice {
                text: "Error: 429 rate limited".into(),
            },
            meta: TranscriptEntryMeta {
                is_error: true,
                ..Default::default()
            },
        },
        TranscriptEntry {
            index: 2,
            kind: TranscriptEntryKind::Shell {
                command: "echo hi".into(),
                output: "hi\n".into(),
                excluded_from_context: false,
                state: TranscriptShellState::Finished {
                    exit_code: Some(0),
                    cancelled: false,
                    timed_out: false,
                    truncated: false,
                },
            },
            meta: TranscriptEntryMeta::default(),
        },
        TranscriptEntry {
            index: 3,
            kind: TranscriptEntryKind::CompactionSummary {
                tokens_before: 12000,
                summary: "Compacted history".into(),
            },
            meta: TranscriptEntryMeta::default(),
        },
    ];
    let host = MockHost::new(Arc::clone(&reg), entries);
    let text = layout_text(&host.run_layout());
    assert!(text.contains("error ×2"), "{text}");
    assert!(text.contains("! echo hi"), "{text}");
    assert!(text.contains("[compaction]"), "{text}");
    assert!(text.contains("12,000 tokens"), "{text}");
}

#[test]
fn tidy_tool_groups_three_levels_running_delay_and_pinned_joints() {
    let (_plugin, reg) = build_tidy_registry(TidyConfig {
        style: TidyStyle::Frame,
        collapse_turns: TidyCollapseTurns::Off,
        group_tools: true,
        group_open: false,
        ..TidyConfig::default()
    });
    let entries = vec![
        TranscriptEntry {
            index: 0,
            kind: TranscriptEntryKind::Tool {
                id: ToolCallId::new("t1"),
                name: "read".into(),
                detail: None,
                input: Some(json!({"path": "a.rs"}).to_string()),
                output: Some("line1\nline2\n".into()),
                render_result: Some(json!({"durationMs": 120.0})),
                state: TranscriptToolState::Succeeded,
                started_elapsed_ms: None,
                expanded: false,
                preview_diff: None,
                has_extension_override: false,
            },
            meta: TranscriptEntryMeta::default(),
        },
        TranscriptEntry {
            index: 1,
            kind: TranscriptEntryKind::Tool {
                id: ToolCallId::new("t2"),
                name: "bash".into(),
                detail: None,
                input: Some(json!({"command": "sleep 2"}).to_string()),
                output: None,
                render_result: None,
                state: TranscriptToolState::Running,
                started_elapsed_ms: Some(250),
                expanded: false,
                preview_diff: None,
                has_extension_override: false,
            },
            meta: TranscriptEntryMeta::default(),
        },
    ];
    let mut host = MockHost::new(Arc::clone(&reg), entries);
    host.is_running = true;

    // Level 0 folded: running < 1000ms hides running row and requests ~750ms repaint.
    let l0 = host.run_layout();
    let l0_text = layout_text(&l0);
    assert!(l0_text.contains("▸ 2 calls"), "{l0_text}");
    assert!(
        !l0_text.contains("sleep 2"),
        "running < 1000ms stays hidden:\n{l0_text}"
    );
    assert!(
        l0.next_repaint_in_ms.is_some_and(|ms| ms <= 750),
        "expected reveal timer <= 750ms, got {:?}",
        l0.next_repaint_in_ms
    );

    // Click group header -> Level 1 open.
    let header_spot = l0.blocks[0]
        .spots
        .iter()
        .find(|s| s.action_id == ACTION_GROUP_HEADER)
        .expect("group header spot")
        .clone();
    let env = host.layout_env();
    reg.dispatch_spot_event(&header_spot, TuiSpotEvent::Click, &host.entries, &env);
    let l1_text = layout_text(&host.run_layout());
    assert!(l1_text.contains("▾ 2 calls"), "{l1_text}");
    assert!(l1_text.contains("a.rs"), "{l1_text}");
    assert!(l1_text.contains("sleep 2"), "{l1_text}");
}

#[test]
fn tidy_turns_fold_persist_open_rail_and_frame_final_reply_with_transforms() {
    let (_plugin, reg) = build_tidy_registry(TidyConfig {
        style: TidyStyle::Frame,
        collapse_turns: TidyCollapseTurns::AfterRun,
        message_header_style: TidyHeaderStyle::Split,
        reply_metrics: true,
        hex_swatches: true,
        code_blocks: true,
        ..TidyConfig::default()
    });
    let entries = vec![
        TranscriptEntry {
            index: 0,
            kind: TranscriptEntryKind::User {
                text: "Explain #ff00aa".into(),
            },
            meta: TranscriptEntryMeta {
                timestamp_ms: Some(1_000),
                ..Default::default()
            },
        },
        TranscriptEntry {
            index: 1,
            kind: TranscriptEntryKind::Assistant {
                text: String::new(),
                thinking: "checking file".into(),
                segments: vec![TranscriptAssistantSegment::Thinking("checking file".into())],
                streaming: false,
                error: None,
            },
            meta: TranscriptEntryMeta {
                timestamp_ms: Some(2_000),
                has_tool_calls: true,
                ..Default::default()
            },
        },
        TranscriptEntry {
            index: 2,
            kind: TranscriptEntryKind::Tool {
                id: ToolCallId::new("tool-1"),
                name: "read".into(),
                detail: None,
                input: Some(json!({"path": "a.rs"}).to_string()),
                output: Some("fn a() {}".into()),
                render_result: Some(json!({"durationMs": 500.0})),
                state: TranscriptToolState::Succeeded,
                started_elapsed_ms: None,
                expanded: false,
                preview_diff: None,
                has_extension_override: false,
            },
            meta: TranscriptEntryMeta::default(),
        },
        TranscriptEntry {
            index: 3,
            kind: TranscriptEntryKind::Assistant {
                text: "Color #ff00aa\n> Quoted line\n```rs\nlet x = 1;\n```".into(),
                thinking: String::new(),
                segments: vec![TranscriptAssistantSegment::Text(
                    "Color #ff00aa\n> Quoted line\n```rs\nlet x = 1;\n```".into(),
                )],
                streaming: false,
                error: None,
            },
            meta: TranscriptEntryMeta {
                timestamp_ms: Some(5_000),
                provider: Some("anthropic".into()),
                model: Some("claude-sonnet-4".into()),
                duration_ms: Some(1_000),
                output_tokens: Some(100),
                ..Default::default()
            },
        },
    ];

    // Simulate live turn start & settle to verify PersistCustomEntry `"pi-tidy:turn"`.
    reg.dispatch_tui_event(
        TuiLifecycleEvent::Agent(&pi_core::AgentEvent::TurnStart),
        1_000,
    );
    let effects = reg.dispatch_tui_event(
        TuiLifecycleEvent::AgentSettled {
            aborted: false,
            entries: &entries,
        },
        6_000,
    );
    assert!(effects.iter().any(|e| matches!(
        e,
        TuiEffect::PersistCustomEntry { custom_type, data }
            if custom_type == TURN_ENTRY_TYPE && data["outcome"] == "completed"
    )));

    let host = MockHost::new(Arc::clone(&reg), entries);
    let layout = host.run_layout();
    let folded_text = layout_text(&layout);
    assert!(folded_text.contains("▸ took 5s"), "{folded_text}");
    assert!(folded_text.contains("● #ff00aa"), "{folded_text}");
    assert!(folded_text.contains("claude-sonnet-4"), "{folded_text}");
    assert!(folded_text.contains("100 tok/s"), "{folded_text}");
    assert!(
        folded_text.contains(&format!("╭─ rs {}", crate::icons::COPY_CHIP)),
        "{folded_text}"
    );
    assert!(folded_text.contains("│ let x = 1;"), "{folded_text}");
    assert!(folded_text.contains("╰─"), "{folded_text}");
    // Code blocks stay detached inside the closed reply frame (never welded into outer borders).
    assert!(!folded_text.contains("├─"), "{folded_text}");
    assert!(!folded_text.contains("─┤"), "{folded_text}");
    // Blockquote copy chip stays off the outer left border and sits cleanly after the quote text.
    assert!(
        !folded_text.contains(&format!("│{}", crate::icons::COPY_CHIP)),
        "{folded_text}"
    );
    assert!(
        folded_text.contains(&format!("│ Quoted line {}", crate::icons::COPY_CHIP)),
        "{folded_text}"
    );

    // Every line in the closed reply frame keeps equal outer width, unbroken `│ ... │` side walls,
    // muted inner code-block brackets, and accurately positioned copy-chip spots.
    let reply_block = layout.blocks.last().expect("final reply block");
    let frame_widths: Vec<usize> = reply_block
        .lines
        .iter()
        .map(crate::tui::chrome::line_width)
        .collect();
    assert!(
        frame_widths.iter().all(|&w| w == frame_widths[0]),
        "all closed-frame rows must share the same outer width: {frame_widths:?}\n{folded_text}"
    );
    for line in reply_block
        .lines
        .iter()
        .skip(1)
        .take(reply_block.lines.len().saturating_sub(2))
    {
        let plain: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        let trimmed = plain.trim();
        assert!(
            trimmed.starts_with("│ ") && trimmed.ends_with(" │"),
            "interior frame row must keep unbroken `│ ... │` walls: {plain:?}"
        );
    }
    let muted_border = host.theme().fg(pi_plugin::ratatui::ThemeToken::BorderMuted);
    assert!(
        reply_block.lines.iter().any(|line| {
            line.spans
                .iter()
                .any(|s| s.content == "╭─" && s.style == muted_border)
        }),
        "code block bracket must use BorderMuted"
    );
    let copy_spots: Vec<_> = reply_block
        .spots
        .iter()
        .filter(|s| s.action_id == ACTION_COPY_CHIP)
        .collect();
    assert_eq!(
        copy_spots.len(),
        3,
        "expected reply header + quote + code block copy chips: {copy_spots:?}"
    );
    for spot in copy_spots {
        let plain: String = reply_block.lines[spot.line]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        let mut col = 0usize;
        let mut found = String::new();
        for ch in plain.chars() {
            let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if col >= spot.col_start && col < spot.col_end {
                found.push(ch);
            }
            col += w;
        }
        assert_eq!(
            found,
            crate::icons::COPY_CHIP,
            "copy spot col range {:?}..{:?} must land on chip glyph in {plain:?}",
            spot.col_start,
            spot.col_end
        );
    }
}

#[test]
fn tidy_closed_frame_wrapped_blockquote_chip_falls_back_to_last_line_with_room() {
    let (_plugin, reg) = build_tidy_registry(TidyConfig {
        style: TidyStyle::Frame,
        collapse_turns: TidyCollapseTurns::Off,
        ..TidyConfig::default()
    });
    let entries = vec![TranscriptEntry {
        index: 0,
        kind: TranscriptEntryKind::Assistant {
            text: "> alpha beta gamma delta epsilon\n> tail".into(),
            thinking: String::new(),
            segments: vec![TranscriptAssistantSegment::Text(
                "> alpha beta gamma delta epsilon\n> tail".into(),
            )],
            streaming: false,
            error: None,
        },
        meta: TranscriptEntryMeta::default(),
    }];
    // `width = 40`, `pad = 1` -> `available = 38`, `content_w = 34`.
    // Line 0 is `"│ alpha beta gamma delta epsilon"` (32 chars + 2 = 34 -> 0 room left for chip).
    // Line 1 is `"│ tail"` (6 chars -> plenty of room for ` ❐`).
    let mut host = MockHost::new(Arc::clone(&reg), entries);
    host.width = 40;
    let layout = host.run_layout();
    let reply_block = layout.blocks.last().expect("reply block");
    let text = layout_text(&layout);
    assert!(
        text.contains(&format!("│ tail {}", crate::icons::COPY_CHIP)),
        "expected chip on second quote line when first line is full:\n{text}"
    );
    assert!(
        !text.contains(&format!("│{}", crate::icons::COPY_CHIP)),
        "quote chip must never touch outer frame border:\n{text}"
    );
    let widths: Vec<usize> = reply_block
        .lines
        .iter()
        .map(crate::tui::chrome::line_width)
        .collect();
    assert!(
        widths.iter().all(|&w| w == widths[0]),
        "all frame rows must stay aligned: {widths:?}\n{text}"
    );
}

#[test]
fn tidy_anchors_delegate_notices_through_codemode_and_counts_in_turn() {
    let (_plugin, reg) = build_tidy_registry(TidyConfig {
        collapse_turns: TidyCollapseTurns::AfterRun,
        ..TidyConfig::default()
    });
    let entries = vec![
        TranscriptEntry {
            index: 0,
            kind: TranscriptEntryKind::User {
                text: "delegate".into(),
            },
            meta: TranscriptEntryMeta {
                timestamp_ms: Some(1_000),
                ..Default::default()
            },
        },
        TranscriptEntry {
            index: 1,
            kind: TranscriptEntryKind::Tool {
                id: ToolCallId::new("parent-cm"),
                name: "codemode".into(),
                detail: None,
                input: Some(json!({"code": "spawn()"}).to_string()),
                output: Some("launched".into()),
                render_result: Some(json!({
                    "details": { "calls": [{ "id": "child-sub", "name": "spawn_agent", "status": "ok" }] }
                })),
                state: TranscriptToolState::Succeeded,
                started_elapsed_ms: None,
                expanded: false,
                preview_diff: None,
                has_extension_override: false,
            },
            meta: TranscriptEntryMeta::default(),
        },
        TranscriptEntry {
            index: 2,
            kind: TranscriptEntryKind::Custom {
                entry: json!({
                    "customType": "billion-context:delegate-notification",
                    "details": {
                        "version": 1,
                        "runs": [{ "runId": "r1", "status": "completed", "originToolCallId": "child-sub" }]
                    }
                }),
                fallback: "Subagent finished".into(),
                is_message: true,
            },
            meta: TranscriptEntryMeta {
                timestamp_ms: Some(2_000),
                ..Default::default()
            },
        },
        TranscriptEntry {
            index: 3,
            kind: TranscriptEntryKind::Assistant {
                text: "All set".into(),
                thinking: String::new(),
                segments: vec![TranscriptAssistantSegment::Text("All set".into())],
                streaming: false,
                error: None,
            },
            meta: TranscriptEntryMeta {
                timestamp_ms: Some(3_000),
                ..Default::default()
            },
        },
    ];
    let host = MockHost::new(Arc::clone(&reg), entries);
    let text = layout_text(&host.run_layout());
    assert!(text.contains("sub-agents 1 completed"), "{text}");
    assert!(
        !text.contains("Subagent finished"),
        "anchored notice hidden from top level:\n{text}"
    );
}

#[test]
fn tidy_copy_filter_strips_frames_on_full_and_partial_drag() {
    let (_plugin, reg) = build_tidy_registry(TidyConfig::default());
    let rows = [
        " ╭─ bash ──────────╮ ",
        " │ $ echo hello    │ ",
        " │ hello           │ ",
        " ╰─────────────────╯ ",
    ];
    let cleaned = reg.apply_copy_filters(
        "raw",
        &rows,
        TuiCopyRange {
            start_row: 0,
            start_col: 0,
            end_row: 3,
            end_col: 20,
        },
    );
    assert_eq!(cleaned, "$ echo hello\nhello");
}

#[test]
fn tidy_settings_overlay_renders_live_previews_cancels_and_commits_minimal_diff() {
    let (plugin, reg) = build_tidy_registry(TidyConfig::default());
    let host = MockHost::new(Arc::clone(&reg), Vec::new());

    // 1. Live preview edit + Esc restores original config.
    let mut overlay = TidySettingsOverlay::new(Arc::clone(&plugin.ui_state), None);
    let area = Rect::new(0, 0, 76, 18);
    let mut buf = Buffer::empty(area);
    overlay.render(area, &mut buf, &host);
    let rendered: String = (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("tidy settings"), "{rendered}");
    assert!(rendered.contains("collapseTurns"), "{rendered}");

    // Row 0 is collapseTurns: AfterRun -> Live live preview.
    assert_eq!(
        overlay.handle_key(TuiKeyEvent::plain(TuiKeyCode::Right)),
        TuiOverlayUpdate::Handled
    );
    assert_eq!(
        plugin.ui_state.config().collapse_turns,
        TidyCollapseTurns::Live
    );

    // Cancel restores AfterRun.
    assert_eq!(
        overlay.handle_key(TuiKeyEvent::plain(TuiKeyCode::Esc)),
        TuiOverlayUpdate::Cancel
    );
    overlay.on_cancel();
    assert_eq!(
        plugin.ui_state.config().collapse_turns,
        TidyCollapseTurns::AfterRun
    );

    // 2. Commit produces minimal diff with only changed keys.
    let mut overlay2 = TidySettingsOverlay::new(Arc::clone(&plugin.ui_state), None);
    overlay2.handle_key(TuiKeyEvent::plain(TuiKeyCode::Right)); // collapseTurns -> Live
    let outcome = match overlay2.handle_key(TuiKeyEvent::plain(TuiKeyCode::Enter)) {
        TuiOverlayUpdate::Complete(out) => out,
        other => panic!("expected Complete, got {other:?}"),
    };
    assert_eq!(outcome.changed_keys, vec!["collapseTurns"]);
    assert_eq!(
        outcome.patch,
        TidyConfigPatch {
            collapse_turns: Some(TidyCollapseTurns::Live),
            ..Default::default()
        }
    );
    assert_eq!(
        outcome.patch.to_json_patch(),
        json!({ "collapseTurns": "live" })
    );
}

#[test]
fn tidy_settings_overlay_tab_switches_scopes_transfers_edits_and_shows_overrides() {
    use crate::{InMemoryTidySettingsStore, TidySettingsScopeInfo, TidySettingsStore};

    let render_overlay = |overlay: &TidySettingsOverlay, host: &MockHost| -> String {
        let area = Rect::new(0, 0, 84, 18);
        let mut buf = Buffer::empty(area);
        overlay.render(area, &mut buf, host);
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    // 1. Project has no tidy section -> smart default selects global; Tab moves pending edit to project.
    let store_global_default = InMemoryTidySettingsStore::new()
        .with_scopes(vec![
            TidySettingsScopeInfo::writable("global", "global")
                .with_location("~/.pi/agent/settings.json")
                .with_default(true),
            TidySettingsScopeInfo::writable("project", "project")
                .with_location(".pi/settings.json"),
        ])
        .with_scoped_value("global", json!({ "enabled": true, "style": "frame" }));
    let resolved = crate::command::resolve_tidy_scopes(&store_global_default, None).unwrap();
    assert_eq!(resolved.active().info.id, "global");

    let initial_cfg =
        TidyConfig::from_settings(store_global_default.get_effective().unwrap().as_ref());
    let (plugin, reg) = build_tidy_registry(initial_cfg);
    let host = MockHost::new(Arc::clone(&reg), Vec::new());

    let mut overlay = TidySettingsOverlay::from_scopes(Arc::clone(&plugin.ui_state), resolved);
    let rendered = render_overlay(&overlay, &host);
    assert!(rendered.contains("[global]"), "{rendered}");
    assert!(rendered.contains("~/.pi/agent/settings.json"), "{rendered}");
    assert!(rendered.contains("Tab scope"), "{rendered}");

    // Edit row 0 (collapseTurns: AfterRun -> Live) then press Tab to switch save destination to project.
    overlay.handle_key(TuiKeyEvent::plain(TuiKeyCode::Right));
    assert_eq!(
        plugin.ui_state.config().collapse_turns,
        TidyCollapseTurns::Live
    );
    overlay.handle_key(TuiKeyEvent::plain(TuiKeyCode::Tab));
    let rendered_project = render_overlay(&overlay, &host);
    assert!(rendered_project.contains("[project]"), "{rendered_project}");
    assert!(
        rendered_project.contains(".pi/settings.json"),
        "{rendered_project}"
    );
    assert_eq!(
        plugin.ui_state.config().collapse_turns,
        TidyCollapseTurns::Live
    );

    let outcome = match overlay.handle_key(TuiKeyEvent::plain(TuiKeyCode::Enter)) {
        TuiOverlayUpdate::Complete(out) => out,
        other => panic!("expected Complete, got {other:?}"),
    };
    assert_eq!(outcome.target_scope.as_deref(), Some("project"));
    assert_eq!(outcome.changed_keys, vec!["collapseTurns"]);
    assert_eq!(
        outcome.patch.to_json_patch(),
        json!({ "collapseTurns": "live" })
    );

    // 2. Project already defines tidy.style -> smart default picks project; Tab to global reveals
    //    global's base value, marks project override, and keeps live preview truthful.
    let store_project_override = InMemoryTidySettingsStore::new()
        .with_scopes(vec![
            TidySettingsScopeInfo::writable("global", "global")
                .with_location("~/.pi/agent/settings.json")
                .with_default(true),
            TidySettingsScopeInfo::writable("project", "project")
                .with_location(".pi/settings.json"),
        ])
        .with_scoped_value("global", json!({ "enabled": true, "style": "frame" }))
        .with_scoped_value("project", json!({ "style": "rail" }));

    let resolved2 = crate::command::resolve_tidy_scopes(&store_project_override, None).unwrap();
    assert_eq!(resolved2.active().info.id, "project");
    let effective_cfg =
        TidyConfig::from_settings(store_project_override.get_effective().unwrap().as_ref());
    assert_eq!(effective_cfg.style, TidyStyle::Rail);
    let (plugin2, reg2) = build_tidy_registry(effective_cfg);
    let host2 = MockHost::new(Arc::clone(&reg2), Vec::new());

    let mut overlay2 = TidySettingsOverlay::from_scopes(Arc::clone(&plugin2.ui_state), resolved2);
    let rendered_proj = render_overlay(&overlay2, &host2);
    assert!(rendered_proj.contains("[project]"), "{rendered_proj}");
    assert!(
        rendered_proj.contains(".pi/settings.json"),
        "{rendered_proj}"
    );

    // Tab switches to global: project overrides `style`, so status warns and live preview keeps rail.
    overlay2.handle_key(TuiKeyEvent::plain(TuiKeyCode::Tab));
    let rendered_glob = render_overlay(&overlay2, &host2);
    assert!(rendered_glob.contains("[global]"), "{rendered_glob}");
    assert!(
        rendered_glob.contains("project overrides 1"),
        "{rendered_glob}"
    );
    // Edit collapseTurns on global (not overridden by project) -> live preview updates collapseTurns
    // while preserving project's style=rail.
    overlay2.handle_key(TuiKeyEvent::plain(TuiKeyCode::Right));
    assert_eq!(
        plugin2.ui_state.config().collapse_turns,
        TidyCollapseTurns::Live
    );
    assert_eq!(plugin2.ui_state.config().style, TidyStyle::Rail);
    overlay2.on_cancel();
    assert_eq!(
        plugin2.ui_state.config().collapse_turns,
        TidyCollapseTurns::AfterRun
    );
    assert_eq!(plugin2.ui_state.config().style, TidyStyle::Rail);

    // 3. Untrusted project -> Tab cannot switch and surfaces the unavailable reason inline.
    let store_untrusted = InMemoryTidySettingsStore::new().with_scopes(vec![
        TidySettingsScopeInfo::writable("global", "global")
            .with_location("~/.pi/agent/settings.json")
            .with_default(true),
        TidySettingsScopeInfo::read_only(
            "project",
            "project",
            "Project settings require project trust; use /trust and /reload first",
        )
        .with_location(".pi/settings.json"),
    ]);
    let resolved3 = crate::command::resolve_tidy_scopes(&store_untrusted, None).unwrap();
    assert_eq!(resolved3.active().info.id, "global");
    let err = crate::command::resolve_tidy_scopes(&store_untrusted, Some("project")).unwrap_err();
    assert!(err.to_string().contains("project trust"), "{err}");

    let (plugin3, reg3) = build_tidy_registry(TidyConfig::default());
    let host3 = MockHost::new(Arc::clone(&reg3), Vec::new());
    let mut overlay3 = TidySettingsOverlay::from_scopes(Arc::clone(&plugin3.ui_state), resolved3);
    overlay3.handle_key(TuiKeyEvent::plain(TuiKeyCode::Tab));
    let rendered_blocked = render_overlay(&overlay3, &host3);
    assert!(rendered_blocked.contains("[global]"), "{rendered_blocked}");
    assert!(
        rendered_blocked.contains("project unavailable:"),
        "{rendered_blocked}"
    );
}

#[test]
fn tidy_prepare_reads_tidy_settings_store_and_defaults_disabled() {
    use crate::InMemoryTidySettingsStore;

    let empty_ctx = PrepareContext::default();
    let default_plugin = TidyPlugin::prepare(&empty_ctx, ()).unwrap().unwrap();
    assert!(!default_plugin.config().enabled);

    let store = Arc::new(InMemoryTidySettingsStore::new().with_value(json!({
        "enabled": true,
        "style": "frame",
        "diffContext": 9,
        "toolRowLines": 2,
        "userMessageStyle": "rail",
        "toolColors": {}
    })));
    let configured = TidyPlugin::from_store(store).unwrap();
    let cfg = configured.config();
    assert!(cfg.enabled);
    assert_eq!(cfg.style, TidyStyle::Frame);
    assert_eq!(cfg.diff_context, 4);
    assert_eq!(cfg.tool_row_lines, 2);
    assert_eq!(cfg.user_message_style, TidySurfaceStyle::Rail);
    assert!(cfg.tool_colors.is_empty());

    // FollowStyle emits null in JSON patch to clear explicit override.
    let patch = TidyConfigPatch {
        user_message_style: Some(TidySurfaceStyle::FollowStyle),
        ..Default::default()
    };
    assert_eq!(patch.to_json_patch(), json!({ "userMessageStyle": null }));
}

#[test]
fn tidy_block_cache_reuses_settled_blocks_and_copy_chips_use_span_range_hover() {
    use pi_plugin::ratatui::TuiHoverBand;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingHost<'a> {
        inner: &'a MockHost,
        markdown_calls: AtomicUsize,
    }

    impl TuiHost for CountingHost<'_> {
        fn theme(&self) -> &dyn TuiTheme {
            self.inner.theme()
        }

        fn render_entry_default(&self, index: usize, width: usize) -> Option<RenderedBlock> {
            self.inner.render_entry_default(index, width)
        }

        fn render_tool_body(
            &self,
            index: usize,
            width: usize,
            expanded: bool,
            unframed: bool,
        ) -> Option<RenderedView> {
            self.inner
                .render_tool_body(index, width, expanded, unframed)
        }

        fn render_markdown(&self, source: &str, opts: MarkdownOpts<'_>) -> RenderedView {
            self.markdown_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.render_markdown(source, opts)
        }

        fn render_diff(&self, req: DiffRenderRequest<'_>) -> Option<Vec<Line<'static>>> {
            self.inner.render_diff(req)
        }

        fn highlight_code(&self, lang: &str, source: &str) -> Vec<Line<'static>> {
            self.inner.highlight_code(lang, source)
        }

        fn render_latex(
            &self,
            source: &str,
            render_math: bool,
            width: usize,
        ) -> Vec<Line<'static>> {
            self.inner.render_latex(source, render_math, width)
        }
    }

    let (plugin, reg) = build_tidy_registry(TidyConfig {
        enabled: true,
        style: TidyStyle::Rail,
        collapse_turns: TidyCollapseTurns::Off,
        ..TidyConfig::default()
    });
    let entries = vec![
        TranscriptEntry {
            index: 0,
            kind: TranscriptEntryKind::User {
                text: "first question".to_string(),
            },
            meta: TranscriptEntryMeta {
                timestamp_ms: Some(1_700_000_000_000),
                ..Default::default()
            },
        },
        TranscriptEntry {
            index: 1,
            kind: TranscriptEntryKind::Assistant {
                thinking: String::new(),
                text: "First settled answer with `code`.".to_string(),
                segments: Vec::new(),
                streaming: false,
                error: None,
            },
            meta: TranscriptEntryMeta::default(),
        },
        TranscriptEntry {
            index: 2,
            kind: TranscriptEntryKind::User {
                text: "second question".to_string(),
            },
            meta: TranscriptEntryMeta {
                timestamp_ms: Some(1_700_000_005_000),
                ..Default::default()
            },
        },
        TranscriptEntry {
            index: 3,
            kind: TranscriptEntryKind::Assistant {
                thinking: String::new(),
                text: "Streaming reply".to_string(),
                segments: Vec::new(),
                streaming: true,
                error: None,
            },
            meta: TranscriptEntryMeta::default(),
        },
    ];

    let mut host = MockHost::new(Arc::clone(&reg), entries);
    host.is_running = true;

    let run = |host: &MockHost| -> (TranscriptLayout, usize) {
        let counter = CountingHost {
            inner: host,
            markdown_calls: AtomicUsize::new(0),
        };
        let env = host.layout_env();
        let stock = |entries: &[TranscriptEntry], _env: &TuiLayoutEnv<'_>, h: &dyn TuiHost| {
            let blocks = entries
                .iter()
                .filter_map(|e| h.render_entry_default(e.index, host.width))
                .collect();
            TranscriptLayout {
                blocks,
                next_repaint_in_ms: None,
            }
        };
        let layout = host
            .registry
            .run_transcript_middleware(&host.entries, &env, &counter, &stock);
        (layout, counter.markdown_calls.load(Ordering::Relaxed))
    };

    let (first, first_calls) = run(&host);
    assert!(first_calls >= 2, "expected initial markdown renders");

    // Every copy_chip spot uses TuiHoverBand::SpanRange so hover paints at draw time.
    let copy_spots: Vec<_> = first
        .blocks
        .iter()
        .flat_map(|block| block.spots.iter())
        .filter(|spot| spot.action_id == ACTION_COPY_CHIP)
        .collect();
    assert!(!copy_spots.is_empty(), "expected copy_chip spots");
    assert!(
        copy_spots
            .iter()
            .all(|spot| spot.hover_band == TuiHoverBand::SpanRange),
        "copy_chip spots must use SpanRange hover band"
    );

    // Appending a streaming token only re-renders the streaming assistant reply, NOT settled items.
    if let TranscriptEntryKind::Assistant { text, .. } = &mut host.entries[3].kind {
        text.push_str(" more tokens");
    }
    let (_second, delta_calls) = run(&host);
    assert_eq!(
        delta_calls, 1,
        "settled blocks should hit TidyBlockRenderCache across streaming deltas"
    );

    // Changing Tidy config bumps config_revision and re-renders cached blocks cleanly.
    plugin.ui_state.with_config_mut(|cfg| {
        cfg.style = TidyStyle::Frame;
    });
    let (_third, reconfig_calls) = run(&host);
    assert!(
        reconfig_calls >= 2,
        "config revision change must re-render cached blocks"
    );
}
