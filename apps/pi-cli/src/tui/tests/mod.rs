mod command_completions;
mod commands_and_pickers;
mod composer_and_selection;
mod presenters;
mod subagents;
mod transcript_and_layout;

use super::bottom_pane::*;
use super::clipboard::ClipboardWriter;
use super::components::{ComposerInput, SelectionList};
use super::controller::*;
use super::layout_cache::*;
use super::message::AppMessage;
use super::session_catalog::*;
use super::slash_commands::*;
use super::state::*;
use super::terminal::*;
use super::text_selection::{ScreenSelection, ScreenTextSurface};
use super::transcript::*;
use super::view::*;
use super::*;
use crate::commands::auth::AuthProviderInfo;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use pi_core::{
    AgentEvent, ContentBlock, Message, ModelId, ModelSpec, ProviderId, StopReason, ToolCallId,
};
use pi_plugin::CommandSpec;
use pi_session::{
    AgentSession, AgentSessionEvent, AgentSessionOptions, CompactionEntry, MultiSessionManager,
    PreparedSessionGeneration, QueueSnapshot, SessionEntry, SessionGenerationRequest,
    SessionHeader, SessionRecord, SessionRuntimeInventory,
};
use ratatui::Terminal;
use ratatui::backend::{CrosstermBackend, TestBackend};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::{TerminalOptions, Viewport};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
struct RecordingClipboard {
    text: Option<String>,
}

impl ClipboardWriter for RecordingClipboard {
    fn set_text(&mut self, text: &str) -> Result<(), String> {
        self.text = Some(text.to_string());
        Ok(())
    }
}

struct FailingClipboard;

fn billed_usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> pi_core::Usage {
    pi_core::Usage {
        input,
        output,
        cache_read,
        cache_write,
        total_tokens: input + output + cache_read + cache_write,
        ..pi_core::Usage::default()
    }
}

fn agent_message(message: Message) -> pi_session::AgentMessage {
    pi_session::AgentMessage::from_message(message).unwrap()
}

fn raw_json(value: serde_json::Value) -> Arc<serde_json::value::RawValue> {
    Arc::from(serde_json::value::to_raw_value(&value).unwrap())
}

impl ClipboardWriter for FailingClipboard {
    fn set_text(&mut self, _text: &str) -> Result<(), String> {
        Err("clipboard denied".to_string())
    }
}

fn demo_app() -> App {
    App {
        extension_surface: extensions::ExtensionSurface::default(),
        transcript_meta: HashMap::new(),
        transcript: vec![
            TranscriptItem::User("把插件 reload 的边界再收紧一点。".to_string()),
            TranscriptItem::Assistant {
                thinking: String::new(),
                text: "我会保留正在运行的 session，并原子替换完整插件 generation。\n\n- 新请求看到新 generation\n- 当前请求继续使用旧 generation".to_string(),
                segments: Vec::new(),
                streaming: false,
                error: None,
            },
            TranscriptItem::Tool {
                render_result: None,
                id: ToolCallId::new("call-read"),
                name: "read".to_string(),
                detail: Some("crates/pi-runtime/src/lib.rs".to_string()),
                input: Some("{\n  \"path\": \"crates/pi-runtime/src/lib.rs\"\n}".to_string()),
                output: Some("file contents".to_string()),
                state: ToolState::Succeeded,
            },
            TranscriptItem::Shell {
                command: "cargo test -p pi-runtime".to_string(),
                output: "running 18 tests\ntest result: ok. 18 passed".to_string(),
                excluded_from_context: false,
                state: ShellState::Finished {
                    exit_code: Some(0),
                    cancelled: false,
                    timed_out: false,
                    truncated: false,
                },
            },
        ],
        show_startup_header: false,
        transcript_layout_cache: RefCell::new(TranscriptLayoutCache::default()),
        input: ComposerInput::from_text("继续完善 reload 测试"),
        input_history: InputHistory::default(),
        status: "Ready".to_string(),
        queue: QueueSnapshot {
            steering: Vec::new(),
            follow_up: vec!["完成后跑完整测试".to_string()],
            items: Vec::new(),
        },
        command_specs: vec![CommandSpec {
            name: "skill:code-review".to_string(),
            description: "Review changes against repository standards".to_string(),
            argument_hint: Some("[task]".to_string()),
        }],
        command_catalog: Vec::new(),
        command_completions: Vec::new(),
        model_specs: Vec::new(),
        registered_plugins: RegisteredPluginInventory::default(),
        session_choices: Vec::new(),
        session_choices_source: None,
        active_workspace_preset: None,
        tree_choices: Vec::new(),
        fork_choices: Vec::new(),
        login_providers: Vec::new(),
        logout_providers: Vec::new(),
        command_palette: RefCell::new(SelectionList::default()),
        dismissed_completion: None,
        view_stack: Vec::new(),
        view_selection: RefCell::new(SelectionList::default()),
        selector_state: SelectorState::default(),
        streaming_assistant: None,
        awaiting_assistant: false,
        working_started_at: None,
        tool_started_at: HashMap::new(),
        bash_line: None,
        provider: "openai-compatible".to_string(),
        model: "gpt-5.6-sol".to_string(),
        thinking: "high".to_string(),
        cwd: "/workspace/project".to_string(),
        session_name: None,
        session_tokens: 12_450,
        session_usage: pi_core::Usage {
            input: 8_450,
            output: 4_000,
            total_tokens: 12_450,
            ..pi_core::Usage::default()
        },
        latest_cache_hit_rate: None,
        git_branch: Some("main".to_string()),
        context_tokens: Some(8_192),
        last_context_messages: None,
        is_running: false,
        compacting: false,
        tools_expanded: false,
        hide_thinking_block: false,
        item_expanded_overrides: HashMap::new(),
        overrides_revision: 0,
        tool_edit_previews: HashMap::new(),
        pending_edit_preview_jobs: Vec::new(),
        async_edit_previews: false,
        presenters: Arc::new(pi_coding::builtin_tool_presenters()),
        tui_registry: Arc::new(pi_plugin::ratatui::TuiRegistry::default()),
        runtime_env: pi_core::Environment::empty(),
        plugin_overlay: None,
        plugin_overlay_signal: None,
        hovered_tui_spot: None,
        hovered_pointer_shape: super::terminal::PointerShape::Default,
        tui_ui_revision: 0,
        tui_next_repaint_at: Cell::new(None),
        tui_effect_repaint_at: None,
        pending_tui_effects: Vec::new(),
        pending_tui_commands: Vec::new(),
        last_tui_region_areas: RefCell::new(Vec::new()),
        last_plugin_popover_area: Cell::new(Rect::default()),
        last_plugin_bottom_pane_area: Cell::new(Rect::default()),
        activities: super::presentation::ActivityState::default(),
        agent_dir: None,
        theme_override: None,
        theme_cache: RefCell::new(ThemeCache::default()),
        startup_header_cache: RefCell::new(StartupHeaderCache::default()),
        workspace_files_cache: RefCell::new(None),
        suggestions_cache: RefCell::new(None),
        composer_had_wide_glyphs: Cell::new(false),
        theme_file_stamp: None,
        theme_revision: 0,
        theme_preview_backup: None,
        available_themes: vec![
            theme::SYSTEM_THEME_NAME.to_string(),
            "dark".to_string(),
            "light".to_string(),
        ],
        quantize_256: false,
        keybindings: keybindings::KeybindingsManager::default(),
        ui_settings: settings_view::UiSettingsState::default(),
        scoped_models_picker: settings_view::ScopedModelsPicker::default(),
        last_transcript_area: Cell::new(Rect::default()),
        jump_to_latest_rect: Cell::new(None),
        fullscreen: true,
        scrollbar_interaction: super::components::scrollbar::ScrollbarInteraction::default(),
        flash_toast: None,
        last_click: None,
        suppress_next_left_mouse_up: false,
        selection_auto_scroll: None,
        appearance: Cell::new(TerminalAppearance::Dark),
        has_terminal_background: Cell::new(true),
        terminal_colors: Cell::new(super::system_theme::TerminalColors::default()),
        animation_frame: 0,
        transcript_scroll: Cell::new(TranscriptScroll::new()),
        scroll_input: ScrollInputNormalizer::with_events_per_tick(1),
        screen_selection: None,
        search: super::search::TranscriptSearchState::default(),
        image_cache: RefCell::new(HashMap::new()),
        trust_prompt: None,
        pending_auth: None,
        login_dialog: None,
        pending_host_op: None,
        epoch: 1,
        quit: false,
    }
}

fn render_app(app: &App, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(255, 255, 255)));
    terminal.draw(|frame| draw(frame, app, palette)).unwrap();
    let buffer = terminal.backend().buffer();
    let mut screen = String::new();
    for y in 0..height {
        let mut line = String::new();
        for x in 0..width {
            line.push_str(buffer[(x, y)].symbol());
        }
        screen.push_str(line.trim_end());
        screen.push('\n');
    }
    screen
}

fn mouse_event(kind: MouseEventKind) -> MouseEvent {
    MouseEvent {
        kind,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    }
}

fn blank_surface(width: u16, height: u16) -> ScreenTextSurface {
    let area = Rect::new(0, 0, width, height);
    ScreenTextSurface::capture(&ratatui::buffer::Buffer::empty(area))
}

fn drag_screen_selection(
    app: &mut App,
    surface: &ScreenTextSurface,
    start: (u16, u16),
    end: (u16, u16),
) {
    for (kind, (column, row)) in [
        (MouseEventKind::Down(MouseButton::Left), start),
        (MouseEventKind::Drag(MouseButton::Left), end),
        (MouseEventKind::Up(MouseButton::Left), end),
    ] {
        handle_mouse(
            MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            },
            app,
            surface,
        );
    }
}

fn contrast_ratio(foreground: Color, background: (u8, u8, u8)) -> f64 {
    let Color::Rgb(red, green, blue) = foreground else {
        panic!("expected a true-color syntax highlight, got {foreground:?}");
    };
    let foreground = relative_luminance((red, green, blue));
    let background = relative_luminance(background);
    let (lighter, darker) = if foreground > background {
        (foreground, background)
    } else {
        (background, foreground)
    };
    (lighter + 0.05) / (darker + 0.05)
}

fn relative_luminance((red, green, blue): (u8, u8, u8)) -> f64 {
    fn channel(value: u8) -> f64 {
        let value = f64::from(value) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    }

    0.2126 * channel(red) + 0.7152 * channel(green) + 0.0722 * channel(blue)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn find_buffer_row(
    buffer: &ratatui::buffer::Buffer,
    width: u16,
    height: u16,
    needle: &str,
) -> Option<u16> {
    (0..height).find(|&y| {
        let row = (0..width)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>();
        row.contains(needle)
    })
}

fn find_buffer_position(
    buffer: &ratatui::buffer::Buffer,
    width: u16,
    height: u16,
    needle: &str,
) -> Option<(u16, u16)> {
    (0..height).find_map(|y| {
        (0..width)
            .find(|&x| {
                (x..width)
                    .map(|column| buffer[(column, y)].symbol())
                    .collect::<String>()
                    .starts_with(needle)
            })
            .map(|x| (x, y))
    })
}
