//! Unit tests for `pi-plugin-starline`'s Ratatui footer, hit-testing, plugin-owned runtime
//! state, settings overlay, and anchored pill popovers.

use std::sync::Arc;

use pi_core::{
    AssistantMessage, ContextBudget, ContextCategory, ContextCategoryUsage, ContextRequestUsage,
    Environment, Message, StopReason, Usage, UsageCost,
};
use pi_plugin::EmptyActivityLookup;
use pi_plugin::ratatui::buffer::Buffer;
use pi_plugin::ratatui::layout::Rect;
use pi_plugin::ratatui::style::{Color, Style};
use pi_plugin::ratatui::text::Line;
use pi_plugin::ratatui::{
    DiffRenderRequest, MarkdownOpts, RenderedBlock, RenderedView, ThemeBgToken, ThemeToken,
    TuiAppearance, TuiCursor, TuiEffect, TuiHost, TuiKeyCode, TuiKeyEvent, TuiKeyModifiers,
    TuiLayoutEnv, TuiMouseButton, TuiMouseEvent, TuiMouseEventKind, TuiOverlay,
    TuiOverlayPlacement, TuiOverlayUpdate, TuiRegionWidget, TuiTheme,
};

use crate::config::{StarlineConfig, StarlineIconMode, StarlineSegment};
use crate::probes::{GitFileChange, GitProbeSnapshot, RuntimeProbeSnapshot};
use crate::runtime_state::{StarlineRuntimeState, StarlineSessionSnapshot};

use super::footer::{StarlineEditorHint, StarlineFooterRegion};
use super::overlays::{PillPopoverOverlay, StarlineSettingsOverlay};
use super::state::StarlineUiState;

struct FakeTheme {
    ascii_only: bool,
}

impl TuiTheme for FakeTheme {
    fn appearance(&self) -> TuiAppearance {
        TuiAppearance::Dark
    }

    fn fg(&self, _token: ThemeToken) -> Style {
        Style::default().fg(Color::White)
    }

    fn fg_color(&self, _token: ThemeToken) -> Option<Color> {
        Some(Color::Cyan)
    }

    fn bg(&self, _token: ThemeBgToken) -> Option<Color> {
        Some(Color::Rgb(30, 34, 42))
    }

    fn resolve_color(&self, spec: &str) -> Option<Color> {
        if spec == "customMessageBg" {
            Some(Color::Rgb(30, 34, 42))
        } else {
            None
        }
    }

    fn rgb(&self, r: u8, g: u8, b: u8) -> Color {
        Color::Rgb(r, g, b)
    }

    fn quantize_256(&self) -> bool {
        false
    }

    fn ascii_only(&self) -> bool {
        self.ascii_only
    }
}

struct FakeHost {
    theme: FakeTheme,
    extension_statuses: Vec<(String, String)>,
}

impl TuiHost for FakeHost {
    fn theme(&self) -> &dyn TuiTheme {
        &self.theme
    }

    fn render_entry_default(&self, _index: usize, _width: usize) -> Option<RenderedBlock> {
        None
    }

    fn render_tool_body(
        &self,
        _index: usize,
        _width: usize,
        _expanded: bool,
        _unframed: bool,
    ) -> Option<RenderedView> {
        None
    }

    fn render_markdown(&self, _source: &str, _opts: MarkdownOpts<'_>) -> RenderedView {
        RenderedView::default()
    }

    fn render_diff(&self, _req: DiffRenderRequest<'_>) -> Option<Vec<Line<'static>>> {
        None
    }

    fn highlight_code(&self, _lang: &str, _source: &str) -> Vec<Line<'static>> {
        Vec::new()
    }

    fn render_latex(&self, _source: &str, _render_math: bool, _width: usize) -> Vec<Line<'static>> {
        Vec::new()
    }

    fn extension_statuses(&self) -> Vec<(String, String)> {
        self.extension_statuses.clone()
    }
}

fn buffer_text(buf: &Buffer) -> String {
    let mut out = String::new();
    for y in buf.area.y..buf.area.bottom() {
        for x in buf.area.x..buf.area.right() {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn sample_runtime() -> Arc<StarlineRuntimeState> {
    let runtime = Arc::new(StarlineRuntimeState::new());
    runtime.set_snapshot_for_test(StarlineSessionSnapshot {
        provider: "openai-compatible".to_string(),
        model: "gpt-5.6-sol".to_string(),
        context_window: Some(200_000),
        thinking: "high".to_string(),
        session_name: Some("starline-dev".to_string()),
        workspace_preset: None,
        usage: Usage {
            input: 10_000,
            output: 2_500,
            cache_read: 4_000,
            cache_write: 0,
            total_tokens: 16_500,
            cost: UsageCost {
                input: 0.01,
                output: 0.02,
                cache_read: 0.002,
                cache_write: 0.0,
                total: 0.032,
                ..UsageCost::default()
            },
            ..Usage::default()
        },
        latest_cache_hit_rate: Some(40.0),
        context_tokens: Some(48_000),
        is_compacting: false,
        working_started_at_ms: None,
        last_turn_duration_ms: None,
        last_tps: None,
        tps_samples: Vec::new(),
    });
    runtime.set_context_budget_for_test(Some(ContextBudget {
        context_window: Some(200_000),
        reserve_tokens: 16_000,
        free_tokens: Some(136_000),
        request: ContextRequestUsage {
            model: "gpt-5.6-sol".to_string(),
            estimated_tokens: 48_000,
            categories: vec![
                ContextCategoryUsage {
                    category: ContextCategory::SystemPrompt,
                    tokens: 6_000,
                    items: Vec::new(),
                },
                ContextCategoryUsage {
                    category: ContextCategory::Messages,
                    tokens: 42_000,
                    items: Vec::new(),
                },
            ],
            undeclared_mcp_tools: Vec::new(),
        },
    }));
    runtime.set_pending_messages_for_test(vec!["Check error handling".to_string()], Vec::new());
    runtime
}

fn sample_env(runtime_env: &Environment) -> TuiLayoutEnv<'_> {
    TuiLayoutEnv {
        width: 120,
        pad: 1,
        tools_expanded: false,
        hide_thinking: false,
        is_running: false,
        animation_frame: 0,
        now_ms: 10_000,
        hovered_spot: None,
        activities: &EmptyActivityLookup,
        density: pi_plugin::PresentationDensity::Comfortable,
        icon_set: pi_plugin::PresentationIconSet::Unicode,
        active_provider: "openai-compatible",
        active_model: "gpt-5.6-sol",
        expand_hint: "ctrl+o",
        code_block_indent: "  ",
        hyperlinks: false,
        show_images: false,
        cwd: "/Users/dev/work/pi-rs",
        env: runtime_env,
    }
}

#[test]
fn disabled_starline_reports_zero_height_for_clean_fallback() {
    let runtime = sample_runtime();
    let ui_state = Arc::new(StarlineUiState::new(StarlineConfig::default(), runtime));
    let region = StarlineFooterRegion::new(ui_state);
    let runtime_env = Environment::empty();
    let env = sample_env(&runtime_env);
    let host = FakeHost {
        theme: FakeTheme { ascii_only: false },
        extension_statuses: Vec::new(),
    };
    assert_eq!(region.desired_height(100, &env, &host), 0);
}

#[test]
fn enabled_starline_renders_pills_hover_cursor_and_run_command_effects() {
    let cfg = StarlineConfig {
        enabled: true,
        icon_mode: StarlineIconMode::Ascii,
        ..StarlineConfig::default()
    };
    let runtime = sample_runtime();
    runtime
        .probes()
        .set_git_snapshot_for_test(Some(GitProbeSnapshot {
            cwd: "/Users/dev/work/pi-rs".to_string(),
            branch: Some("feat/native".to_string()),
            ahead: 2,
            behind: 0,
            staged: 1,
            modified: 1,
            untracked: 0,
            conflicted: 0,
            stashes: 1,
            changed_files: vec![GitFileChange {
                status: "M.".to_string(),
                path: "src/lib.rs".to_string(),
            }],
        }));
    runtime
        .probes()
        .set_runtime_snapshot_for_test(Some(RuntimeProbeSnapshot {
            cwd: "/Users/dev/work/pi-rs".to_string(),
            kind: "rust",
            version: Some("1.98.0".to_string()),
        }));
    let ui_state = Arc::new(StarlineUiState::new(cfg, runtime));

    let region = StarlineFooterRegion::new(Arc::clone(&ui_state));
    let runtime_env = Environment::empty();
    let env = sample_env(&runtime_env);
    let host = FakeHost {
        theme: FakeTheme { ascii_only: true },
        extension_statuses: vec![("ext".to_string(), "sync ok".to_string())],
    };

    assert_eq!(region.desired_height(120, &env, &host), 1);
    let area = Rect::new(0, 19, 120, 1);
    let mut buf = Buffer::empty(Rect::new(0, 0, 120, 20));
    region.render(area, &mut buf, &env, &host);

    let line = buffer_text(&buf);
    assert!(line.contains("gpt-5.6-sol"), "{line}");
    assert!(line.contains("high"), "{line}");
    assert!(line.contains("feat/native *2 ↑2 ≡1"), "{line}");
    assert!(
        !line.contains("rust 1.98.0"),
        "runtime pill should be hidden by default: {line}"
    );
    assert!(line.contains("24%"), "{line}");
    assert!(line.contains("1 queued"), "{line}");

    // Opting in to Runtime renders the probed toolchain pill.
    let mut opt_in_cfg = ui_state.config();
    opt_in_cfg.segments.push(StarlineSegment::Runtime);
    let opt_in_state = Arc::new(StarlineUiState::new(opt_in_cfg, ui_state.runtime().clone()));
    let opt_in_region = StarlineFooterRegion::new(opt_in_state);
    let mut opt_in_buf = Buffer::empty(Rect::new(0, 0, 120, 20));
    opt_in_region.render(area, &mut opt_in_buf, &env, &host);
    assert!(
        buffer_text(&opt_in_buf).contains("rust 1.98.0"),
        "explicitly enabled runtime pill should render"
    );

    // Model pill is clickable -> Pointer hover + RunCommand("/model").
    let (model_x, _) = ui_state.anchor_for_segment(StarlineSegment::Model);
    assert_eq!(
        region.hover_cursor(model_x + 1, 0, area, &env, &host),
        TuiCursor::Pointer
    );
    let click_model = region.handle_mouse(
        TuiMouseEvent {
            kind: TuiMouseEventKind::Press,
            button: TuiMouseButton::Left,
            x: i32::from(model_x + 1),
            y: 0,
            screen_x: model_x + 1,
            screen_y: 19,
            width: 120,
            height: 1,
            shift: false,
            alt: false,
            ctrl: false,
            wheel_delta: None,
            click_count: None,
        },
        area,
        &env,
        &host,
    );
    assert_eq!(click_model, TuiEffect::RunCommand("/model".to_string()));

    // Context pill without a live launcher emits `/starline context` command.
    let (ctx_x, _) = ui_state.anchor_for_segment(StarlineSegment::Context);
    let click_ctx = region.handle_mouse(
        TuiMouseEvent {
            kind: TuiMouseEventKind::Press,
            button: TuiMouseButton::Left,
            x: i32::from(ctx_x + 1),
            y: 0,
            screen_x: ctx_x + 1,
            screen_y: 19,
            width: 120,
            height: 1,
            shift: false,
            alt: false,
            ctrl: false,
            wheel_delta: None,
            click_count: None,
        },
        area,
        &env,
        &host,
    );
    assert_eq!(
        click_ctx,
        TuiEffect::RunCommand("/starline context".to_string())
    );
}

#[test]
fn plugin_hooks_track_tps_usage_and_populate_popover_and_editor_hint() {
    use pi_plugin::ratatui::TuiEditorHint;

    let cfg = StarlineConfig {
        enabled: true,
        show_editor_hint: true,
        ..StarlineConfig::default()
    };
    let runtime = sample_runtime();
    let ui_state = Arc::new(StarlineUiState::new(cfg, Arc::clone(&runtime)));
    let hint = StarlineEditorHint::new(Arc::clone(&ui_state));
    let runtime_env = Environment::empty();
    let env = sample_env(&runtime_env);
    let host = FakeHost {
        theme: FakeTheme { ascii_only: true },
        extension_statuses: Vec::new(),
    };

    // Simulate Plugin agent_start -> message_end -> agent_settled (2s, 160 output tokens => 80 t/s).
    runtime.on_agent_start(1_000);
    let msg = Message::Assistant(Arc::new(AssistantMessage {
        duration_ms: Some(2_000),
        thinking_level: None,
        provider_thinking_level: None,
        content: Vec::new(),
        api: "openai-completions".to_string(),
        provider: pi_core::ProviderId::new("openai-compatible"),
        model: pi_core::ModelId::new("gpt-5.6-sol"),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: Usage {
            output: 160,
            total_tokens: 160,
            ..Usage::default()
        },
        stop_reason: StopReason::Stop,
        error_message: None,
        deferred: None,
        raw_stop_reason: None,
        end_turn: Some(true),
        timestamp_ms: 3_000,
    }));
    runtime.on_message_end(&msg, None, 3_000);
    runtime.on_agent_settled(None, 3_000, None, false);

    let snap = runtime.snapshot();
    assert!((snap.last_tps.unwrap() - 80.0).abs() < 0.1);
    assert!((snap.average_tps().unwrap() - 80.0).abs() < 0.1);
    assert_eq!(snap.last_turn_duration_ms, Some(2_000));
    assert_eq!(snap.tps_samples.len(), 1);

    // Editor hint reports context % and TPS directly from plugin-owned state.
    let hint_text = hint.hint(&env, &host).expect("editor hint active");
    assert!(hint_text.contains("ctx 24%"), "{hint_text}");
    assert!(hint_text.contains("80 t/s"), "{hint_text}");

    // Popover renders Context breakdown from SessionContext::context_budget().
    let pop = PillPopoverOverlay::new(Arc::clone(&ui_state), StarlineSegment::Context, 4, 19);
    assert!(matches!(
        pop.placement(),
        TuiOverlayPlacement::Popover {
            dismiss_on_outside_click: true,
            ..
        }
    ));
    let mut buf = Buffer::empty(Rect::new(0, 0, 60, 14));
    pop.render(Rect::new(0, 0, 56, 12), &mut buf, &host);
    let pop_text = buffer_text(&buf);
    assert!(pop_text.contains("System prompt"), "{pop_text}");
    assert!(pop_text.contains("24.0%"), "{pop_text}");
}

#[test]
fn settings_overlay_previews_live_and_restores_on_cancel_or_emits_patch_on_save() {
    let runtime = sample_runtime();
    let ui_state = Arc::new(StarlineUiState::new(StarlineConfig::default(), runtime));
    let mut overlay = StarlineSettingsOverlay::new(
        Arc::clone(&ui_state),
        Some("global".into()),
        "global".into(),
    );

    let upd = overlay.handle_key(TuiKeyEvent {
        code: TuiKeyCode::Char(' '),
        modifiers: TuiKeyModifiers::default(),
    });
    assert!(matches!(upd, TuiOverlayUpdate::Handled));
    assert!(ui_state.config().enabled);

    let cancel = overlay.handle_key(TuiKeyEvent {
        code: TuiKeyCode::Esc,
        modifiers: TuiKeyModifiers::default(),
    });
    assert!(matches!(cancel, TuiOverlayUpdate::Cancel));
    assert!(!ui_state.config().enabled);

    let mut overlay2 = StarlineSettingsOverlay::new(
        Arc::clone(&ui_state),
        Some("global".into()),
        "global".into(),
    );
    overlay2.handle_key(TuiKeyEvent {
        code: TuiKeyCode::Char(' '),
        modifiers: TuiKeyModifiers::default(),
    });
    let done = overlay2.handle_key(TuiKeyEvent {
        code: TuiKeyCode::Enter,
        modifiers: TuiKeyModifiers::default(),
    });
    match done {
        TuiOverlayUpdate::Complete(outcome) => {
            assert_eq!(outcome.target_scope.as_deref(), Some("global"));
            assert_eq!(outcome.patch.enabled, Some(true));
            assert!(outcome.patch.icon_mode.is_none());
        }
        other => panic!("expected Complete outcome, got {other:?}"),
    }
}

fn mouse_event(kind: TuiMouseEventKind, x: i32, y: i32, area: Rect) -> TuiMouseEvent {
    TuiMouseEvent {
        kind,
        button: TuiMouseButton::Left,
        x,
        y,
        screen_x: area.x.saturating_add(x.max(0) as u16),
        screen_y: area.y.saturating_add(y.max(0) as u16),
        width: area.width,
        height: area.height,
        shift: false,
        alt: false,
        ctrl: false,
        wheel_delta: None,
        click_count: None,
    }
}

#[test]
fn context_popover_renders_10x8_grid_and_live_fallback_without_context_budget() {
    use crate::runtime_state::TestLiveContext;
    use pi_core::ToolSpec;
    use serde_json::value::RawValue;

    let runtime = Arc::new(StarlineRuntimeState::new());
    runtime.set_snapshot_for_test(StarlineSessionSnapshot {
        provider: "anthropic".to_string(),
        model: "claude-sonnet-4".to_string(),
        context_window: Some(200_000),
        thinking: "high".to_string(),
        context_tokens: None, // No model turn yet!
        ..StarlineSessionSnapshot::default()
    });
    let raw_schema = Arc::from(
        RawValue::from_string(
            r#"{"type":"object","properties":{"path":{"type":"string"}}}"#.into(),
        )
        .unwrap(),
    );
    let make_tool = |name: &str, desc: &str| ToolSpec {
        name: name.to_string(),
        label: name.to_string(),
        description: desc.to_string(),
        parameters: Arc::clone(&raw_schema),
        output_schema: None,
        constrained_sampling: None,
        execution_mode: pi_core::ToolExecutionMode::Parallel,
        prompt_snippet: None,
        prompt_guidelines: Vec::new(),
    };
    runtime.set_live_context_for_test(Some(TestLiveContext {
        system_prompt: format!(
            "{}\n\n<project_context>\n{}\n</project_context>\n\n<skills>\n{}\n</skills>",
            "Base instructions. ".repeat(300),
            "AGENTS.md rules. ".repeat(200),
            "Skill catalog entry. ".repeat(150),
        ),
        all_tools: vec![
            make_tool("read", &"Read a file from disk. ".repeat(40)),
            make_tool("mcp__docs__search", &"Search docs via MCP. ".repeat(40)),
        ],
        active_tools: vec!["read".to_string(), "mcp__docs__search".to_string()],
        context_entries: Vec::new(),
        reserve_tokens: 16_000,
    }));

    let cfg = StarlineConfig {
        enabled: true,
        icon_mode: StarlineIconMode::Ascii,
        ..StarlineConfig::default()
    };
    let ui_state = Arc::new(StarlineUiState::new(cfg, Arc::clone(&runtime)));

    // Footer pill displays estimated `~` percentage before turn 1 instead of `--`.
    let region = StarlineFooterRegion::new(Arc::clone(&ui_state));
    let runtime_env = Environment::empty();
    let env = sample_env(&runtime_env);
    let host = FakeHost {
        theme: FakeTheme { ascii_only: true },
        extension_statuses: Vec::new(),
    };
    let mut footer_buf = Buffer::empty(Rect::new(0, 0, 120, 1));
    region.render(Rect::new(0, 0, 120, 1), &mut footer_buf, &env, &host);
    let footer_text = buffer_text(&footer_buf);
    assert!(footer_text.contains("ctx ~"), "{footer_text}");

    // Popover renders 10x8 ASCII grid + per-module breakdown + "estimated, no turn yet" note.
    let pop = PillPopoverOverlay::new(Arc::clone(&ui_state), StarlineSegment::Context, 4, 19);
    let mut buf = Buffer::empty(Rect::new(0, 0, 68, 15));
    pop.render(Rect::new(0, 0, 66, 14), &mut buf, &host);
    let text = buffer_text(&buf);
    assert!(text.contains("Context · ~"), "{text}");
    assert!(text.contains("System prompt"), "{text}");
    assert!(text.contains("Tools"), "{text}");
    assert!(text.contains("MCP tools"), "{text}");
    assert!(text.contains("Memory"), "{text}");
    assert!(text.contains("Skills"), "{text}");
    assert!(text.contains("Autocompact buffer"), "{text}");
    assert!(text.contains("Free space"), "{text}");
    assert!(text.contains("estimated, no turn yet"), "{text}");
    assert!(text.contains("S "), "expected ASCII grid cells:\n{text}");
    assert!(text.contains("· "), "expected ASCII free cells:\n{text}");

    // Nerd font mode renders Nerd Font category glyphs in grid & legend.
    ui_state.with_config_mut(|c| c.icon_mode = StarlineIconMode::Nerd);
    let nerd_host = FakeHost {
        theme: FakeTheme { ascii_only: false },
        extension_statuses: Vec::new(),
    };
    let mut nerd_buf = Buffer::empty(Rect::new(0, 0, 68, 15));
    pop.render(Rect::new(0, 0, 66, 14), &mut nerd_buf, &nerd_host);
    let nerd_text = buffer_text(&nerd_buf);
    assert!(nerd_text.contains("󰒓"), "{nerd_text}");
    assert!(nerd_text.contains("󰝦"), "{nerd_text}");
}

#[test]
fn model_and_thinking_popovers_support_mouse_hover_click_and_keyboard_selection() {
    use crate::runtime_state::{ModelPickerChoice, ModelPickerChoices, ThinkingPickerChoices};
    use pi_core::{AbortHandle, ThinkingLevel};

    let runtime = sample_runtime();
    runtime.set_model_choices_for_test(Some(ModelPickerChoices {
        choices: vec![
            ModelPickerChoice {
                provider: "openai-compatible".to_string(),
                id: "gpt-5.6-sol".to_string(),
                thinking_level: None,
                current: true,
            },
            ModelPickerChoice {
                provider: "anthropic".to_string(),
                id: "claude-sonnet-4".to_string(),
                thinking_level: Some(ThinkingLevel::Medium),
                current: false,
            },
        ],
        more: 3,
    }));
    runtime.set_thinking_choices_for_test(Some(ThinkingPickerChoices {
        levels: vec![
            ThinkingLevel::Off,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
        ],
        current: Some(ThinkingLevel::High),
        reasoning_supported: true,
    }));

    let ui_state = Arc::new(StarlineUiState::new(
        StarlineConfig {
            enabled: true,
            ..StarlineConfig::default()
        },
        runtime,
    ));
    let host = FakeHost {
        theme: FakeTheme { ascii_only: false },
        extension_statuses: Vec::new(),
    };

    // --- Model picker popover ---
    let (abort, signal) = AbortHandle::new();
    let mut model_pop =
        PillPopoverOverlay::new(Arc::clone(&ui_state), StarlineSegment::Model, 2, 19)
            .with_abort(abort);
    let area = Rect::new(0, 12, 58, 6);
    let mut buf = Buffer::empty(Rect::new(0, 0, 60, 20));
    model_pop.render(area, &mut buf, &host);
    let rendered = buffer_text(&buf);
    assert!(rendered.contains("gpt-5.6-sol"), "{rendered}");
    assert!(rendered.contains("claude-sonnet-4"), "{rendered}");
    assert!(rendered.contains("+3 more — open /model"), "{rendered}");

    // Hovering row 1 (y = 2: top border=0, row0=1, row1=2) selects claude-sonnet-4.
    let hover = model_pop.handle_mouse(mouse_event(TuiMouseEventKind::Move, 4, 2, area), area);
    assert_eq!(hover, TuiOverlayUpdate::Handled);

    // Clicking row 1 emits Batch([/model ..., /thinking medium]) and aborts to close popover.
    let click = model_pop.handle_mouse(mouse_event(TuiMouseEventKind::Press, 4, 2, area), area);
    assert_eq!(
        click,
        TuiOverlayUpdate::Effect(TuiEffect::Batch(vec![
            TuiEffect::RunCommand("/model anthropic/claude-sonnet-4".to_string()),
            TuiEffect::RunCommand("/thinking medium".to_string()),
        ]))
    );
    assert!(
        signal.is_aborted(),
        "selecting a model should close the popover"
    );

    // Clicking the already-current model closes without running a command.
    let mut model_pop_cur =
        PillPopoverOverlay::new(Arc::clone(&ui_state), StarlineSegment::Model, 2, 19);
    let click_cur =
        model_pop_cur.handle_mouse(mouse_event(TuiMouseEventKind::Press, 4, 1, area), area);
    assert_eq!(click_cur, TuiOverlayUpdate::Complete(()));

    // Clicking the "+3 more — open /model" row runs `/model`.
    let (abort_more, signal_more) = AbortHandle::new();
    let mut model_pop_more =
        PillPopoverOverlay::new(Arc::clone(&ui_state), StarlineSegment::Model, 2, 19)
            .with_abort(abort_more);
    let click_more =
        model_pop_more.handle_mouse(mouse_event(TuiMouseEventKind::Press, 4, 3, area), area);
    assert_eq!(
        click_more,
        TuiOverlayUpdate::Effect(TuiEffect::RunCommand("/model".to_string()))
    );
    assert!(signal_more.is_aborted());

    // --- Thinking picker popover ---
    let (t_abort, t_signal) = AbortHandle::new();
    let mut think_pop =
        PillPopoverOverlay::new(Arc::clone(&ui_state), StarlineSegment::Thinking, 20, 19)
            .with_abort(t_abort);
    let t_area = Rect::new(16, 12, 34, 6);
    // Row 2 (y = 3: border=0, off=1, low=2, medium=3) -> `/thinking medium`.
    assert_eq!(
        think_pop.handle_mouse(mouse_event(TuiMouseEventKind::Move, 4, 3, t_area), t_area),
        TuiOverlayUpdate::Handled
    );
    assert_eq!(
        think_pop.handle_mouse(mouse_event(TuiMouseEventKind::Press, 4, 3, t_area), t_area),
        TuiOverlayUpdate::Effect(TuiEffect::RunCommand("/thinking medium".to_string()))
    );
    assert!(t_signal.is_aborted());

    // Keyboard Up + Enter from pre-selected `high` (row 3) selects `medium` (row 2).
    let (k_abort, k_signal) = AbortHandle::new();
    let mut think_pop_kb =
        PillPopoverOverlay::new(Arc::clone(&ui_state), StarlineSegment::Thinking, 20, 19)
            .with_abort(k_abort);
    assert_eq!(
        think_pop_kb.handle_key(TuiKeyEvent::plain(TuiKeyCode::Up)),
        TuiOverlayUpdate::Handled
    );
    assert_eq!(
        think_pop_kb.handle_key(TuiKeyEvent::plain(TuiKeyCode::Enter)),
        TuiOverlayUpdate::Effect(TuiEffect::RunCommand("/thinking medium".to_string()))
    );
    assert!(k_signal.is_aborted());
}

#[test]
fn settings_overlay_supports_mouse_hover_click_wheel_and_header_buttons() {
    let runtime = sample_runtime();
    let ui_state = Arc::new(StarlineUiState::new(StarlineConfig::default(), runtime));
    let mut overlay = StarlineSettingsOverlay::new(
        Arc::clone(&ui_state),
        Some("global".into()),
        "global".into(),
    );
    let area = Rect::new(0, 10, 72, 12);
    let host = FakeHost {
        theme: FakeTheme { ascii_only: false },
        extension_statuses: Vec::new(),
    };
    let mut buf = Buffer::empty(Rect::new(0, 0, 72, 22));
    overlay.render(area, &mut buf, &host);
    let rendered = buffer_text(&buf);
    assert!(rendered.contains("[Save]"), "{rendered}");
    assert!(rendered.contains("[Cancel]"), "{rendered}");

    // Hover + click row 0 (`Enabled` at local_y = 3) toggles live config.
    assert_eq!(
        overlay.handle_mouse(mouse_event(TuiMouseEventKind::Move, 6, 3, area), area),
        TuiOverlayUpdate::Handled
    );
    assert_eq!(
        overlay.handle_mouse(mouse_event(TuiMouseEventKind::Press, 6, 3, area), area),
        TuiOverlayUpdate::Handled
    );
    assert!(ui_state.config().enabled);

    // Mouse wheel scrolls down cleanly.
    let mut wheel = mouse_event(TuiMouseEventKind::Wheel, 6, 4, area);
    wheel.wheel_delta = Some(1);
    assert_eq!(overlay.handle_mouse(wheel, area), TuiOverlayUpdate::Handled);

    // Click `[Save]` on title row (local_y = 1, right-aligned before `[Cancel]`).
    let save_x = i32::from(area.width - 1 - 8 - 1 - 3);
    assert_eq!(
        overlay.handle_mouse(mouse_event(TuiMouseEventKind::Move, save_x, 1, area), area),
        TuiOverlayUpdate::Handled
    );
    match overlay.handle_mouse(mouse_event(TuiMouseEventKind::Press, save_x, 1, area), area) {
        TuiOverlayUpdate::Complete(outcome) => {
            assert_eq!(outcome.patch.enabled, Some(true));
        }
        other => panic!("expected Complete on [Save] click, got {other:?}"),
    }

    // Click `[Cancel]` restores original config.
    let mut overlay2 = StarlineSettingsOverlay::new(
        Arc::clone(&ui_state),
        Some("global".into()),
        "global".into(),
    );
    overlay2.handle_mouse(mouse_event(TuiMouseEventKind::Press, 6, 3, area), area);
    assert!(!ui_state.config().enabled);
    let cancel_x = i32::from(area.width - 1 - 4);
    assert_eq!(
        overlay2.handle_mouse(
            mouse_event(TuiMouseEventKind::Press, cancel_x, 1, area),
            area
        ),
        TuiOverlayUpdate::Cancel
    );
    assert!(ui_state.config().enabled);
}
