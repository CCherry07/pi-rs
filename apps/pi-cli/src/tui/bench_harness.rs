//! Deterministic benchmark harness for TUI streaming layout, frame painting, and session discovery.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use pi_core::{Message, ToolCallId};
use pi_session::QueueSnapshot;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use termina::style::RgbColor;

use super::components::{ComposerInput, SelectionList};
use super::layout_cache::TranscriptLayoutCache;
use super::session_catalog::discover_session_choices;
use super::state::SelectorState;
use super::terminal::{ScrollInputNormalizer, UiPalette};
use super::text_selection::ScreenTextSurface;
use super::transcript::{ToolState, TranscriptItem, latest_context_usage};
use super::{
    App, InputHistory, RegisteredPluginInventory, extensions, keybindings, settings_view, theme,
    view,
};

#[doc(hidden)]
pub(crate) mod bench_support {
    use super::*;

    pub fn discover_session_choices_count(current_path: &Path, current_cwd: &Path) -> usize {
        discover_session_choices(current_path, current_cwd).len()
    }

    pub fn latest_context_usage_tokens(messages: &[Message]) -> u64 {
        latest_context_usage(messages).tokens
    }

    pub struct TranscriptBenchHarness {
        app: App,
        terminal: Terminal<TestBackend>,
        palette: UiPalette,
        base_streaming_text: String,
    }

    impl TranscriptBenchHarness {
        pub fn new(
            history_pairs: usize,
            light_appearance: bool,
            width: u16,
            height: u16,
        ) -> Result<Self, String> {
            let mut transcript = Vec::with_capacity(history_pairs * 3 + 1);
            for index in 0..history_pairs {
                transcript.push(TranscriptItem::User(format!(
                    "Investigate performance hotspot #{index} across streaming layout and context tokens."
                )));
                transcript.push(TranscriptItem::Assistant {
                    thinking: String::new(),
                    text: format!(
                        "## Step {index}\n\n- Checked module `pi_cli::tui::view`\n- Verified layout pass {index}\n\n```rust\nfn step_{index}(items: usize) -> usize {{\n    items.saturating_add({index})\n}}\n```"
                    ),
                    segments: Vec::new(),
                    streaming: false,
                    error: None,
                });
                transcript.push(TranscriptItem::Tool {
                    render_result: None,
                    id: ToolCallId::new(format!("call-{index}")),
                    name: "read".to_string(),
                    detail: Some("apps/pi-cli/src/tui/view.rs".to_string()),
                    input: Some("{\"path\":\"apps/pi-cli/src/tui/view.rs\"}".to_string()),
                    output: Some("cached_transcript_layout ok".to_string()),
                    state: ToolState::Succeeded,
                });
            }
            let base_streaming_text =
                "## Streaming Response\n\nAnalyzing frame budget and incremental markdown paint:\n"
                    .to_string();
            let streaming_index = transcript.len();
            transcript.push(TranscriptItem::Assistant {
                thinking: String::new(),
                text: base_streaming_text.clone(),
                segments: Vec::new(),
                streaming: true,
                error: None,
            });
            let background = if light_appearance {
                RgbColor::new(247, 247, 249)
            } else {
                RgbColor::new(23, 23, 25)
            };
            let palette = UiPalette::from_background(Some(background));
            let app = App {
                extension_surface: extensions::ExtensionSurface::default(),
                transcript,
                transcript_meta: HashMap::new(),
                show_startup_header: false,
                transcript_layout_cache: RefCell::new(TranscriptLayoutCache::default()),
                input: ComposerInput::default(),
                input_history: InputHistory::default(),
                status: "Working…".to_string(),
                queue: QueueSnapshot::default(),
                command_specs: Vec::new(),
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
                streaming_assistant: Some(streaming_index),
                awaiting_assistant: false,
                working_started_at: Some(Instant::now()),
                tool_started_at: HashMap::new(),
                bash_line: None,
                provider: "openai-compatible".to_string(),
                model: "gpt-4o-mini".to_string(),
                thinking: "off".to_string(),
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
                is_running: true,
                compacting: false,
                tools_expanded: false,
                hide_thinking_block: false,
                item_expanded_overrides: HashMap::new(),
                overrides_revision: 0,
                tool_edit_previews: HashMap::new(),
                async_edit_previews: false,
                pending_edit_preview_jobs: Vec::new(),
                presenters: std::sync::Arc::new(pi_coding::builtin_tool_presenters()),
                tui_registry: std::sync::Arc::new(pi_plugin::ratatui::TuiRegistry::default()),
                runtime_env: pi_core::Environment::empty(),
                plugin_overlay: None,
                plugin_overlay_signal: None,
                hovered_tui_spot: None,
                hovered_pointer_shape: crate::tui::terminal::PointerShape::Default,
                tui_ui_revision: 0,
                tui_next_repaint_at: Cell::new(None),
                tui_effect_repaint_at: None,
                pending_tui_effects: Vec::new(),
                pending_tui_commands: Vec::new(),
                last_tui_region_areas: RefCell::new(Vec::new()),
                last_plugin_popover_area: Cell::new(Rect::default()),
                last_plugin_bottom_pane_area: Cell::new(Rect::default()),
                activities: crate::tui::presentation::ActivityState::default(),
                agent_dir: None,
                theme_override: None,
                theme_cache: RefCell::new(crate::tui::state::ThemeCache::default()),
                startup_header_cache: RefCell::new(crate::tui::state::StartupHeaderCache::default()),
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
                scrollbar_interaction:
                    super::super::components::scrollbar::ScrollbarInteraction::default(),
                flash_toast: None,
                last_click: None,
                suppress_next_left_mouse_up: false,
                selection_auto_scroll: None,
                appearance: Cell::new(palette.terminal_appearance),
                has_terminal_background: Cell::new(palette.has_background()),
                terminal_colors: Cell::new(palette.terminal_colors),
                animation_frame: 0,
                transcript_scroll: Cell::new(crate::tui::state::TranscriptScroll::new()),
                scroll_input: ScrollInputNormalizer::with_events_per_tick(1),
                screen_selection: None,
                search: super::super::search::TranscriptSearchState::default(),
                image_cache: RefCell::new(HashMap::new()),
                trust_prompt: None,
                pending_auth: None,
                login_dialog: None,
                pending_host_op: None,
                epoch: 1,
                quit: false,
            };
            let terminal = Terminal::new(TestBackend::new(width, height))
                .map_err(|error| error.to_string())?;
            let mut harness = Self {
                app,
                terminal,
                palette,
                base_streaming_text,
            };
            harness.warm_cache()?;
            Ok(harness)
        }

        fn warm_cache(&mut self) -> Result<(), String> {
            let area = self.terminal.size().map_err(|error| error.to_string())?;
            let _ =
                view::extension_surface_areas(Rect::new(0, 0, area.width, area.height), &self.app);
            self.terminal
                .draw(|frame| view::draw(frame, &self.app, self.palette))
                .map_err(|error| error.to_string())?;
            Ok(())
        }

        pub fn reset_streaming_tail(&mut self) -> Result<(), String> {
            if let Some(index) = self.app.streaming_assistant
                && let Some(TranscriptItem::Assistant { text, .. }) =
                    self.app.transcript.get_mut(index)
            {
                text.clone_from(&self.base_streaming_text);
            }
            self.warm_cache()
        }

        pub fn step_streaming_delta(&mut self, delta: &str) -> Result<usize, String> {
            if let Some(index) = self.app.streaming_assistant
                && let Some(TranscriptItem::Assistant { text, .. }) =
                    self.app.transcript.get_mut(index)
            {
                text.push_str(delta);
            }
            let area = self.terminal.size().map_err(|error| error.to_string())?;
            let _ = std::hint::black_box(view::extension_surface_areas(
                Rect::new(0, 0, area.width, area.height),
                &self.app,
            ));
            self.terminal
                .draw(|frame| view::draw(frame, &self.app, self.palette))
                .map_err(|error| error.to_string())?;
            Ok(self.app.transcript.len())
        }

        pub fn draw_cached_frame(&mut self) -> Result<usize, String> {
            self.app.advance_animation();
            let completed = self
                .terminal
                .draw(|frame| view::draw(frame, &self.app, self.palette))
                .map_err(|error| error.to_string())?;
            let areas = view::ui_areas(completed.area, &self.app);
            let surface = ScreenTextSurface::capture(completed.buffer);
            std::hint::black_box(&areas);
            std::hint::black_box(&surface);
            Ok(usize::from(completed.area.width) * usize::from(completed.area.height))
        }
    }
}
