//! Interactive TUI application state, event reduction, and session-rebind lifecycle transitions.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pi_coding::{ProjectTrustOption, ProjectTrustPromptRequest};
use pi_core::{AgentEvent, Message, ModelSpec, StopReason, StreamEvent, ThinkingLevel, ToolCallId};
use pi_plugin::CommandSpec;
use pi_session::{
    AgentSession, AgentSessionEvent, AgentSessionSnapshot, QueueSnapshot, SessionEntry,
    SessionRuntimeInventory, StartupResourceDiagnostic, StartupResourceEntry,
    aggregate_document_usage, current_session_context_tokens,
};
use ratatui::layout::{Position, Rect};

use super::ACTIVITY_FRAME_COUNT;
use super::bottom_pane::BottomPaneView;
use super::components::{ComposerInput, SelectionList};
use super::layout_cache::TranscriptLayoutCache;
use super::message::AppMessage;
use super::session_catalog::{
    SessionChoice, SessionEntryChoice, discover_session_choices_for_workspace,
    session_entry_choices,
};
use super::terminal::{ScrollInputNormalizer, TerminalAppearance};
use super::text_selection::ScreenSelection;
use super::transcript::{
    AssistantSegment, EditPreviewJob, ShellState, ToolEditPreviewEntry, ToolState, TranscriptItem,
    TranscriptItemMeta, assistant_context_usage, assistant_error, assistant_meta,
    assistant_segments, compute_tool_edit_preview, format_tool_input, format_tool_result,
    latest_context_usage, parse_skill_block, push_history_record_with_meta,
    session_entry_token_usage, summarize_tool_args, thinking_text, tool_result_text, user_text,
};
use super::{extensions, footer, keybindings, settings_view, theme};
use crate::commands::auth::{self, AuthProviderInfo};
use crate::modes::assistant_text;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::tui) struct InputHistory {
    pub(in crate::tui) entries: Vec<String>,
    cursor: Option<usize>,
    draft: String,
}

impl InputHistory {
    pub(in crate::tui) fn from_transcript(transcript: &[TranscriptItem]) -> Self {
        let mut history = Self::default();
        for item in transcript {
            if let TranscriptItem::User(input) = item {
                history.record(input);
            }
        }
        history
    }

    pub(in crate::tui) fn record(&mut self, input: &str) {
        let input = input.trim();
        if input.is_empty() {
            return;
        }
        if self.entries.last().is_none_or(|previous| previous != input) {
            self.entries.push(input.to_string());
        }
        self.reset_navigation();
    }

    pub(in crate::tui) fn older(&mut self, current: &str) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        let index = match self.cursor {
            Some(index) => index.saturating_sub(1),
            None => {
                self.draft = current.to_string();
                self.entries.len() - 1
            }
        };
        self.cursor = Some(index);
        Some(self.entries[index].clone())
    }

    pub(in crate::tui) fn newer(&mut self) -> Option<String> {
        let index = self.cursor?;
        if index + 1 < self.entries.len() {
            let next = index + 1;
            self.cursor = Some(next);
            Some(self.entries[next].clone())
        } else {
            self.cursor = None;
            Some(std::mem::take(&mut self.draft))
        }
    }

    pub(in crate::tui) fn reset_navigation(&mut self) {
        self.cursor = None;
        self.draft.clear();
    }

    pub(in crate::tui) fn is_browsing(&self) -> bool {
        self.cursor.is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum AuthOperation {
    Login,
    Logout,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) struct AuthRequest {
    pub(in crate::tui) operation: AuthOperation,
    pub(in crate::tui) provider: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum CtrlCAction {
    ClearComposer,
    Interrupt,
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) struct ThinkingChoice {
    pub(in crate::tui) level: ThinkingLevel,
    pub(in crate::tui) description: &'static str,
}

pub(in crate::tui) const THINKING_CHOICES: [ThinkingChoice; 7] = [
    ThinkingChoice {
        level: ThinkingLevel::Off,
        description: "No reasoning",
    },
    ThinkingChoice {
        level: ThinkingLevel::Minimal,
        description: "Very brief reasoning (~1k tokens)",
    },
    ThinkingChoice {
        level: ThinkingLevel::Low,
        description: "Light reasoning (~2k tokens)",
    },
    ThinkingChoice {
        level: ThinkingLevel::Medium,
        description: "Moderate reasoning (~8k tokens)",
    },
    ThinkingChoice {
        level: ThinkingLevel::High,
        description: "Deep reasoning (~16k tokens)",
    },
    ThinkingChoice {
        level: ThinkingLevel::XHigh,
        description: "Extra-high reasoning (~32k tokens)",
    },
    ThinkingChoice {
        level: ThinkingLevel::Max,
        description: "Maximum reasoning",
    },
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::tui) struct RegisteredPluginInventory {
    pub(in crate::tui) js_extensions: Vec<String>,
    pub(in crate::tui) rust_plugins: Vec<String>,
    pub(in crate::tui) context_files: Vec<StartupResourceEntry>,
    pub(in crate::tui) skills: Vec<StartupResourceEntry>,
    pub(in crate::tui) prompts: Vec<StartupResourceEntry>,
    pub(in crate::tui) diagnostics: Vec<StartupResourceDiagnostic>,
}

impl RegisteredPluginInventory {
    pub(in crate::tui) fn from_runtime(inventory: &SessionRuntimeInventory) -> Self {
        Self {
            js_extensions: inventory.js_extensions().to_vec(),
            rust_plugins: inventory
                .configured_native_plugins()
                .iter()
                .map(ToString::to_string)
                .collect(),
            context_files: inventory.context_files().to_vec(),
            skills: inventory.skills().to_vec(),
            prompts: inventory.prompts().to_vec(),
            diagnostics: inventory.diagnostics().to_vec(),
        }
    }

    pub(in crate::tui) fn has_resources(&self) -> bool {
        !self.context_files.is_empty()
            || !self.skills.is_empty()
            || !self.prompts.is_empty()
            || !self.js_extensions.is_empty()
            || !self.rust_plugins.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) struct LastClickState {
    pub(in crate::tui) timestamp: Instant,
    pub(in crate::tui) count: u8,
    pub(in crate::tui) row: u16,
    pub(in crate::tui) word_start: u16,
    pub(in crate::tui) word_end: u16,
}

pub(in crate::tui) const FLASH_TOAST_DURATION: Duration = Duration::from_millis(1000);
pub(in crate::tui) const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);
pub(in crate::tui) const SELECTION_AUTO_SCROLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::tui) enum ResumeSortMode {
    #[default]
    Threaded,
    Recent,
    Fuzzy,
}

impl ResumeSortMode {
    pub(in crate::tui) fn label(self) -> &'static str {
        match self {
            Self::Threaded => "Threaded",
            Self::Recent => "Recent",
            Self::Fuzzy => "Fuzzy",
        }
    }

    pub(in crate::tui) fn next(self) -> Self {
        match self {
            Self::Threaded => Self::Recent,
            Self::Recent => Self::Fuzzy,
            Self::Fuzzy => Self::Threaded,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(in crate::tui) struct SelectorState {
    pub(in crate::tui) query: String,
    pub(in crate::tui) model_scope_all: bool,
    pub(in crate::tui) resume_all_folders: bool,
    pub(in crate::tui) resume_named_only: bool,
    pub(in crate::tui) resume_sort: ResumeSortMode,
    pub(in crate::tui) resume_show_path: bool,
    pub(in crate::tui) resume_confirm_delete: Option<PathBuf>,
    pub(in crate::tui) resume_renaming: Option<(PathBuf, String)>,
    pub(in crate::tui) tree_filter: pi_settings::TreeFilterModeSetting,
    pub(in crate::tui) tree_folded: HashSet<String>,
    pub(in crate::tui) tree_h_scroll: usize,
    pub(in crate::tui) tree_editing_label: Option<(String, String)>,
}

impl SelectorState {
    pub(in crate::tui) fn reset_transient(&mut self) {
        self.query.clear();
        self.resume_confirm_delete = None;
        self.resume_renaming = None;
        self.tree_editing_label = None;
        self.tree_h_scroll = 0;
    }
}

pub(in crate::tui) struct TrustPromptState {
    pub(in crate::tui) cwd: PathBuf,
    pub(in crate::tui) options: Vec<ProjectTrustOption>,
    pub(in crate::tui) selected: usize,
    pub(in crate::tui) response: Option<tokio::sync::oneshot::Sender<Option<usize>>>,
}

impl From<ProjectTrustPromptRequest> for TrustPromptState {
    fn from(request: ProjectTrustPromptRequest) -> Self {
        Self {
            cwd: request.cwd,
            options: request.options,
            selected: 0,
            response: Some(request.response),
        }
    }
}

/// Explicit state-preservation policy when rebinding `App` to a session snapshot.
pub(in crate::tui) enum SessionRebindScope {
    /// Complete session or generation replacement (`/new`, `/resume`, `/reload`, `/fork`, `/clone`).
    Replacement {
        epoch: u64,
        status_override: Option<String>,
    },
    /// Broadcast channel lagged behind; preserve active composer, history, scroll, and trust prompt.
    LagRecovery,
    /// In-session branch navigation (`/tree`); rebuild transcript while keeping epoch and status.
    TranscriptRefresh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SystemThemeCacheKey {
    appearance: TerminalAppearance,
    has_terminal_background: bool,
    terminal_colors: super::system_theme::TerminalColors,
    quantize_256: bool,
}

#[derive(Default)]
pub(in crate::tui) struct ThemeCache {
    system: Option<(SystemThemeCacheKey, Arc<theme::Theme>)>,
    quantized_override: Option<(Arc<theme::Theme>, Arc<theme::Theme>)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) struct StartupHeaderCacheKey {
    pub(in crate::tui) width: usize,
    pub(in crate::tui) quiet_startup: pi_settings::QuietStartupSetting,
    pub(in crate::tui) tools_expanded: bool,
    pub(in crate::tui) quantize_256: bool,
    pub(in crate::tui) expand_key: String,
    pub(in crate::tui) styles: [ratatui::style::Style; 7],
    pub(in crate::tui) registered_plugins: RegisteredPluginInventory,
}

#[derive(Default)]
pub(in crate::tui) struct StartupHeaderCache {
    pub(in crate::tui) entry: Option<(
        StartupHeaderCacheKey,
        Arc<Vec<ratatui::text::Line<'static>>>,
    )>,
}

pub(in crate::tui) struct WorkspaceFilesCache {
    pub(in crate::tui) cwd: String,
    pub(in crate::tui) include_hidden: bool,
    pub(in crate::tui) captured_at: Instant,
    /// Cached `(relative_path, lowercased_relative_path, is_dir)` entries for `@file` completion.
    pub(in crate::tui) entries: Arc<Vec<(String, String, bool)>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) struct SuggestionsCacheKey {
    pub(in crate::tui) input_revision: u64,
    pub(in crate::tui) input_text: Arc<str>,
    pub(in crate::tui) cwd: String,
    pub(in crate::tui) dismissed_completion: Option<String>,
    pub(in crate::tui) enable_skill_commands: bool,
    pub(in crate::tui) provider: String,
    pub(in crate::tui) model: String,
    pub(in crate::tui) epoch: u64,
    pub(in crate::tui) catalog_fingerprint: u64,
}

pub(in crate::tui) struct SuggestionsCacheEntry {
    pub(in crate::tui) key: SuggestionsCacheKey,
    pub(in crate::tui) captured_at: Instant,
    pub(in crate::tui) is_file_query: bool,
    pub(in crate::tui) suggestions: Arc<Vec<super::slash_commands::CommandSuggestion>>,
}

const CLICK_EXPAND_MIN_REVEAL_ROWS: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClickExpandAnchor {
    old_scroll: usize,
    clicked_line: usize,
    viewport_height: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscriptScrollAnchor {
    /// Pinned to the bottom of the transcript (`scroll_top == max_scroll`).
    FollowingEnd,
    /// Pinned to a specific top row offset (`0..=max_scroll`).
    Top {
        row: usize,
        /// Keep `FollowingEnd` disabled even when `row == max_scroll`
        /// (matches legacy `ScrollView.followSuppressedAtEnd`).
        suppress_follow_at_end: bool,
    },
    /// Scroll-up offset applied before the first layout measurement; resolved into
    /// `Top` as soon as `max_scroll` is known.
    PendingFromBottom(usize),
}

/// Fullscreen transcript scroll state matching Pi's `ScrollView` (`scrollTop` + `followingEnd`).
///
/// Once scrolled away from the bottom, the viewport stays anchored to its top row (`scroll_top`)
/// so streaming appends or expanding/collapsing content below never shift earlier history into
/// view. When `following_end` is true, layout growth tracks the new bottom automatically unless a
/// click-triggered expansion would push the clicked row off the top of the viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tui) struct TranscriptScroll {
    anchor: TranscriptScrollAnchor,
    last_max_scroll: Option<usize>,
    click_expand_anchor: Option<ClickExpandAnchor>,
}

impl TranscriptScroll {
    pub(in crate::tui) const fn new() -> Self {
        Self {
            anchor: TranscriptScrollAnchor::FollowingEnd,
            last_max_scroll: None,
            click_expand_anchor: None,
        }
    }

    pub(in crate::tui) const fn last_max_scroll(self) -> Option<usize> {
        self.last_max_scroll
    }

    pub(in crate::tui) const fn is_following_end(self) -> bool {
        matches!(self.anchor, TranscriptScrollAnchor::FollowingEnd)
    }

    pub(in crate::tui) fn clear_layout_bounds(&mut self) {
        self.last_max_scroll = None;
    }

    pub(in crate::tui) fn resolve_scroll_top(self, max_scroll: usize) -> usize {
        match self.anchor {
            TranscriptScrollAnchor::FollowingEnd => max_scroll,
            TranscriptScrollAnchor::Top { row, .. } => row.min(max_scroll),
            TranscriptScrollAnchor::PendingFromBottom(from_bottom) => {
                max_scroll.saturating_sub(from_bottom.min(max_scroll))
            }
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn offset_from_bottom(self) -> usize {
        match (self.anchor, self.last_max_scroll) {
            (TranscriptScrollAnchor::FollowingEnd, _) => 0,
            (TranscriptScrollAnchor::PendingFromBottom(off), None) => off,
            (TranscriptScrollAnchor::PendingFromBottom(off), Some(max)) => off.min(max),
            (TranscriptScrollAnchor::Top { row, .. }, Some(max)) => {
                max.saturating_sub(row.min(max))
            }
            (TranscriptScrollAnchor::Top { .. }, None) => 0,
        }
    }

    pub(in crate::tui) fn sync_layout(&mut self, max_scroll: usize) -> usize {
        self.last_max_scroll = Some(max_scroll);
        let click_anchor = self.click_expand_anchor.take();
        match self.anchor {
            TranscriptScrollAnchor::FollowingEnd => {
                if let Some(anchor) = click_anchor
                    && max_scroll > anchor.clicked_line
                {
                    let min_top_for_reveal = anchor
                        .clicked_line
                        .saturating_add(CLICK_EXPAND_MIN_REVEAL_ROWS)
                        .saturating_sub(anchor.viewport_height.saturating_sub(1));
                    let row = anchor
                        .old_scroll
                        .max(min_top_for_reveal)
                        .min(anchor.clicked_line)
                        .min(max_scroll);
                    self.anchor = if row >= max_scroll {
                        TranscriptScrollAnchor::FollowingEnd
                    } else {
                        TranscriptScrollAnchor::Top {
                            row,
                            suppress_follow_at_end: false,
                        }
                    };
                    return row;
                }
                max_scroll
            }
            TranscriptScrollAnchor::PendingFromBottom(from_bottom) => {
                let row = max_scroll.saturating_sub(from_bottom.min(max_scroll));
                if row >= max_scroll {
                    self.anchor = TranscriptScrollAnchor::FollowingEnd;
                } else {
                    self.anchor = TranscriptScrollAnchor::Top {
                        row,
                        suppress_follow_at_end: false,
                    };
                }
                row
            }
            TranscriptScrollAnchor::Top {
                row,
                mut suppress_follow_at_end,
            } => {
                let clamped = row.min(max_scroll);
                if clamped < max_scroll {
                    suppress_follow_at_end = false;
                }
                if clamped >= max_scroll && !suppress_follow_at_end {
                    self.anchor = TranscriptScrollAnchor::FollowingEnd;
                } else {
                    self.anchor = TranscriptScrollAnchor::Top {
                        row: clamped,
                        suppress_follow_at_end,
                    };
                }
                clamped
            }
        }
    }

    pub(in crate::tui) fn scroll_up(&mut self, lines: usize) -> bool {
        self.click_expand_anchor = None;
        if lines == 0 {
            return false;
        }
        if let Some(max_scroll) = self.last_max_scroll {
            let start = self.resolve_scroll_top(max_scroll);
            let next = start.saturating_sub(lines);
            let was_following = self.is_following_end();
            let next_following = next >= max_scroll;
            self.anchor = if next_following {
                TranscriptScrollAnchor::FollowingEnd
            } else {
                TranscriptScrollAnchor::Top {
                    row: next,
                    suppress_follow_at_end: false,
                }
            };
            next != start || next_following != was_following
        } else {
            let before = self.anchor;
            self.anchor = match self.anchor {
                TranscriptScrollAnchor::FollowingEnd => {
                    TranscriptScrollAnchor::PendingFromBottom(lines)
                }
                TranscriptScrollAnchor::PendingFromBottom(off) => {
                    TranscriptScrollAnchor::PendingFromBottom(off.saturating_add(lines))
                }
                TranscriptScrollAnchor::Top { row, .. } => TranscriptScrollAnchor::Top {
                    row: row.saturating_sub(lines),
                    suppress_follow_at_end: false,
                },
            };
            self.anchor != before
        }
    }

    pub(in crate::tui) fn scroll_down(&mut self, lines: usize) -> bool {
        self.click_expand_anchor = None;
        if lines == 0 {
            return false;
        }
        if let Some(max_scroll) = self.last_max_scroll {
            let start = self.resolve_scroll_top(max_scroll);
            let next = start.saturating_add(lines).min(max_scroll);
            let was_following = self.is_following_end();
            let next_following = next >= max_scroll;
            self.anchor = if next_following {
                TranscriptScrollAnchor::FollowingEnd
            } else {
                TranscriptScrollAnchor::Top {
                    row: next,
                    suppress_follow_at_end: false,
                }
            };
            next != start || next_following != was_following
        } else {
            let before = self.anchor;
            self.anchor = match self.anchor {
                TranscriptScrollAnchor::FollowingEnd => TranscriptScrollAnchor::FollowingEnd,
                TranscriptScrollAnchor::PendingFromBottom(off) => {
                    let next = off.saturating_sub(lines);
                    if next == 0 {
                        TranscriptScrollAnchor::FollowingEnd
                    } else {
                        TranscriptScrollAnchor::PendingFromBottom(next)
                    }
                }
                TranscriptScrollAnchor::Top { row, .. } => TranscriptScrollAnchor::Top {
                    row: row.saturating_add(lines),
                    suppress_follow_at_end: false,
                },
            };
            self.anchor != before
        }
    }

    pub(in crate::tui) fn scroll_to(
        &mut self,
        target_top: usize,
        max_scroll: usize,
        disable_follow: bool,
    ) -> bool {
        self.click_expand_anchor = None;
        self.last_max_scroll = Some(max_scroll);
        let before = self.anchor;
        let clamped = target_top.min(max_scroll);
        let suppress = disable_follow && clamped >= max_scroll;
        self.anchor = if !suppress && clamped >= max_scroll {
            TranscriptScrollAnchor::FollowingEnd
        } else {
            TranscriptScrollAnchor::Top {
                row: clamped,
                suppress_follow_at_end: suppress,
            }
        };
        self.anchor != before
    }

    pub(in crate::tui) fn scroll_to_end(&mut self) {
        self.click_expand_anchor = None;
        self.anchor = TranscriptScrollAnchor::FollowingEnd;
    }

    pub(in crate::tui) fn note_click_expand_anchor(
        &mut self,
        old_scroll: usize,
        clicked_line: usize,
        viewport_height: usize,
    ) {
        if self.is_following_end() {
            self.click_expand_anchor = Some(ClickExpandAnchor {
                old_scroll,
                clicked_line,
                viewport_height,
            });
        }
    }
}

pub(in crate::tui) struct App {
    pub(in crate::tui) extension_surface: extensions::ExtensionSurface,
    pub(in crate::tui) transcript: Vec<TranscriptItem>,
    pub(in crate::tui) transcript_meta: HashMap<usize, TranscriptItemMeta>,
    pub(in crate::tui) show_startup_header: bool,
    pub(in crate::tui) transcript_layout_cache: RefCell<TranscriptLayoutCache>,
    pub(in crate::tui) input: ComposerInput,
    pub(in crate::tui) input_history: InputHistory,
    pub(in crate::tui) status: String,
    pub(in crate::tui) queue: QueueSnapshot,
    pub(in crate::tui) command_specs: Vec<CommandSpec>,
    pub(in crate::tui) command_catalog: Vec<pi_plugin::CommandCatalogEntry>,
    pub(in crate::tui) command_completions: Vec<pi_plugin::CommandCompletions>,
    pub(in crate::tui) model_specs: Vec<ModelSpec>,
    pub(in crate::tui) registered_plugins: RegisteredPluginInventory,
    pub(in crate::tui) session_choices: Vec<SessionChoice>,
    pub(in crate::tui) session_choices_source: Option<(PathBuf, PathBuf)>,
    pub(in crate::tui) active_workspace_preset: Option<String>,
    pub(in crate::tui) tree_choices: Vec<SessionEntryChoice>,
    pub(in crate::tui) fork_choices: Vec<SessionEntryChoice>,
    pub(in crate::tui) login_providers: Vec<AuthProviderInfo>,
    pub(in crate::tui) logout_providers: Vec<AuthProviderInfo>,
    pub(in crate::tui) command_palette: RefCell<SelectionList>,
    pub(in crate::tui) dismissed_completion: Option<String>,
    pub(in crate::tui) view_stack: Vec<BottomPaneView>,
    pub(in crate::tui) view_selection: RefCell<SelectionList>,
    pub(in crate::tui) selector_state: SelectorState,
    pub(in crate::tui) streaming_assistant: Option<usize>,
    pub(in crate::tui) awaiting_assistant: bool,
    pub(in crate::tui) working_started_at: Option<Instant>,
    pub(in crate::tui) tool_started_at: HashMap<ToolCallId, Instant>,
    pub(in crate::tui) bash_line: Option<usize>,
    pub(in crate::tui) provider: String,
    pub(in crate::tui) model: String,
    pub(in crate::tui) thinking: String,
    pub(in crate::tui) cwd: String,
    pub(in crate::tui) session_name: Option<String>,
    pub(in crate::tui) session_tokens: u64,
    pub(in crate::tui) session_usage: pi_core::Usage,
    pub(in crate::tui) latest_cache_hit_rate: Option<f64>,
    pub(in crate::tui) git_branch: Option<String>,
    pub(in crate::tui) context_tokens: Option<u64>,
    pub(in crate::tui) last_context_messages: Option<Arc<Vec<Message>>>,
    pub(in crate::tui) is_running: bool,
    pub(in crate::tui) compacting: bool,
    pub(in crate::tui) tools_expanded: bool,
    pub(in crate::tui) hide_thinking_block: bool,
    pub(in crate::tui) item_expanded_overrides: HashMap<usize, bool>,
    pub(in crate::tui) overrides_revision: u64,
    pub(in crate::tui) tool_edit_previews: HashMap<ToolCallId, ToolEditPreviewEntry>,
    pub(in crate::tui) pending_edit_preview_jobs: Vec<EditPreviewJob>,
    pub(in crate::tui) async_edit_previews: bool,
    pub(in crate::tui) presenters: Arc<pi_plugin::PresentationRegistry>,
    pub(in crate::tui) tui_registry: Arc<pi_plugin::ratatui::TuiRegistry>,
    pub(in crate::tui) runtime_env: pi_core::Environment,
    pub(in crate::tui) plugin_overlay: Option<Box<dyn pi_plugin::ratatui::ErasedTuiOverlay>>,
    pub(in crate::tui) plugin_overlay_signal: Option<pi_core::AbortSignal>,
    pub(in crate::tui) hovered_tui_spot: Option<(
        pi_plugin::ratatui::TuiSpotKey,
        pi_plugin::ratatui::TuiCursor,
    )>,
    pub(in crate::tui) hovered_pointer_shape: super::terminal::PointerShape,
    pub(in crate::tui) tui_ui_revision: u64,
    pub(in crate::tui) tui_next_repaint_at: Cell<Option<Instant>>,
    pub(in crate::tui) tui_effect_repaint_at: Option<Instant>,
    pub(in crate::tui) pending_tui_effects: Vec<pi_plugin::ratatui::TuiEffect>,
    pub(in crate::tui) pending_tui_commands: Vec<String>,
    pub(in crate::tui) last_tui_region_areas:
        RefCell<Vec<(pi_plugin::ratatui::TuiRegionPlacement, String, Rect)>>,
    pub(in crate::tui) last_plugin_popover_area: Cell<Rect>,
    pub(in crate::tui) last_plugin_bottom_pane_area: Cell<Rect>,
    pub(in crate::tui) activities: super::presentation::ActivityState,
    pub(in crate::tui) agent_dir: Option<PathBuf>,
    pub(in crate::tui) theme_override: Option<Arc<theme::Theme>>,
    pub(in crate::tui) theme_cache: RefCell<ThemeCache>,
    pub(in crate::tui) startup_header_cache: RefCell<StartupHeaderCache>,
    pub(in crate::tui) workspace_files_cache: RefCell<Option<WorkspaceFilesCache>>,
    pub(in crate::tui) suggestions_cache: RefCell<Option<SuggestionsCacheEntry>>,
    pub(in crate::tui) composer_had_wide_glyphs: Cell<bool>,
    pub(in crate::tui) theme_file_stamp: Option<theme::ThemeFileStamp>,
    pub(in crate::tui) theme_revision: u64,
    pub(in crate::tui) theme_preview_backup: Option<String>,
    pub(in crate::tui) available_themes: Vec<String>,
    pub(in crate::tui) quantize_256: bool,
    pub(in crate::tui) keybindings: keybindings::KeybindingsManager,
    pub(in crate::tui) ui_settings: settings_view::UiSettingsState,
    pub(in crate::tui) scoped_models_picker: settings_view::ScopedModelsPicker,
    pub(in crate::tui) last_transcript_area: Cell<Rect>,
    pub(in crate::tui) jump_to_latest_rect: Cell<Option<Rect>>,
    pub(in crate::tui) fullscreen: bool,
    pub(in crate::tui) scrollbar_interaction: super::components::scrollbar::ScrollbarInteraction,
    pub(in crate::tui) flash_toast: Option<(String, Instant)>,
    pub(in crate::tui) last_click: Option<LastClickState>,
    pub(in crate::tui) suppress_next_left_mouse_up: bool,
    pub(in crate::tui) selection_auto_scroll: Option<(i8, Position)>,
    pub(in crate::tui) appearance: Cell<TerminalAppearance>,
    pub(in crate::tui) has_terminal_background: Cell<bool>,
    pub(in crate::tui) terminal_colors: Cell<super::system_theme::TerminalColors>,
    pub(in crate::tui) animation_frame: usize,
    pub(in crate::tui) transcript_scroll: Cell<TranscriptScroll>,
    pub(in crate::tui) scroll_input: ScrollInputNormalizer,
    pub(in crate::tui) screen_selection: Option<ScreenSelection>,
    pub(in crate::tui) search: super::search::TranscriptSearchState,
    pub(in crate::tui) image_cache: RefCell<HashMap<String, Option<(String, String)>>>,
    pub(in crate::tui) trust_prompt: Option<TrustPromptState>,
    pub(in crate::tui) pending_auth: Option<AuthRequest>,
    pub(in crate::tui) login_dialog: Option<super::login_dialog::LoginDialogState>,
    pub(in crate::tui) pending_host_op: Option<pi_plugin::UiHostOperation>,
    pub(in crate::tui) epoch: u64,
    pub(in crate::tui) quit: bool,
}

impl App {
    pub(in crate::tui) fn new(session: &AgentSession, snapshot: &AgentSessionSnapshot) -> Self {
        let mut transcript = Vec::new();
        let mut transcript_meta = HashMap::new();
        let presenters = session.catalog().presenters();
        let tui_registry = session.catalog().registries().tui_registry();
        let runtime_env = session.catalog().env().clone();
        let activities = super::presentation::ActivityState::from_snapshots(&snapshot.activities);
        let mut loaded_session_views = Vec::new();
        let mut session_tokens = 0;
        let mut session_usage = pi_core::Usage::default();
        let mut latest_cache_hit_rate = None;
        let mut context_tokens = Some(latest_context_usage(&snapshot.agent.messages).tokens);
        if let Ok(document) = session.history().load()
            && let Ok(branch) = document.branch()
        {
            for record in &branch {
                push_history_record_with_meta(&mut transcript, &mut transcript_meta, record);
                if tui_registry.has_tui_event_listeners()
                    && let Some(view) = super::ratatui_host::session_record_to_entry_view(record)
                {
                    loaded_session_views.push(view);
                }
            }
            for record in &document.entries {
                if let SessionEntry::Message(entry) = record.entry.as_ref()
                    && let Some(Message::Assistant(assistant)) = entry.message.as_standard()
                {
                    let prompt_tokens = assistant.usage.input
                        + assistant.usage.cache_read
                        + assistant.usage.cache_write;
                    latest_cache_hit_rate = (prompt_tokens > 0).then(|| {
                        (assistant.usage.cache_read as f64 / prompt_tokens as f64) * 100.0
                    });
                }
            }
            session_usage = aggregate_document_usage(&document);
            session_tokens = session_usage.total_tokens;
            let messages = snapshot
                .agent
                .messages
                .iter()
                .cloned()
                .map(|message| {
                    pi_session::AgentMessage::from_message(message)
                        .expect("runtime messages fit the session wire format")
                })
                .collect::<Vec<_>>();
            let branch = branch
                .iter()
                .map(|record| Arc::clone(*record))
                .collect::<Vec<_>>();
            context_tokens = current_session_context_tokens(&branch, &messages)
                .ok()
                .flatten()
                .map(|estimate| estimate.tokens);
        }
        let streaming_assistant = snapshot
            .agent
            .streaming_message
            .as_ref()
            .and_then(|stream| stream.snapshot())
            .and_then(|message| {
                let thinking = thinking_text(&message.content);
                let segments = assistant_segments(&message.content);
                let text = assistant_text(&Message::Assistant(Arc::new(message)))?;
                if text.is_empty() && thinking.is_empty() {
                    return None;
                }
                transcript.push(TranscriptItem::Assistant {
                    thinking,
                    text,
                    segments,
                    streaming: true,
                    error: None,
                });
                Some(transcript.len() - 1)
            });
        let bash_line = snapshot.bash.as_ref().map(|bash| {
            transcript.push(TranscriptItem::Shell {
                command: bash.command.clone(),
                output: bash.output.clone(),
                excluded_from_context: bash.exclude_from_context,
                state: ShellState::Running,
            });
            transcript.len() - 1
        });
        let compacting = snapshot.compaction.is_some();
        let status = if compacting {
            "Compacting context…"
        } else if bash_line.is_some() {
            "Shell running… Esc cancels"
        } else if snapshot.agent.is_running {
            "Agent running… Esc stops"
        } else {
            "Ready"
        };
        let awaiting_assistant = snapshot.agent.is_running
            && streaming_assistant.is_none()
            && snapshot.agent.pending_tool_calls.is_empty()
            && bash_line.is_none()
            && !compacting;
        let cwd_path = super::session_cwd(session);
        let (active_workspace_preset, _) = pi_coding::parse_workspace_preset_metadata(
            session.history().header().metadata.as_deref(),
        );
        let session_choices_source = session
            .history()
            .session_file()
            .map(Path::to_path_buf)
            .or_else(|| {
                use pi_coding::CodingContextExt;
                session
                    .catalog()
                    .env()
                    .agent_dir()
                    .map(|agent_dir| agent_dir.join("sessions/ephemeral.jsonl"))
            })
            .map(|path| (path, cwd_path.clone()));
        let (tree_choices, fork_choices) = session_entry_choices(session);
        let input_history = InputHistory::from_transcript(&transcript);
        let registered_plugins =
            RegisteredPluginInventory::from_runtime(session.runtime_inventory());
        let git_branch = footer::detect_git_branch(&cwd_path);
        let mut app = Self {
            extension_surface: extensions::ExtensionSurface::default(),
            transcript,
            transcript_meta,
            show_startup_header: true,
            transcript_layout_cache: RefCell::new(TranscriptLayoutCache::default()),
            input: ComposerInput::default(),
            input_history,
            status: status.to_string(),
            queue: snapshot.queue.clone(),
            command_specs: session.catalog().command_specs(),
            command_catalog: session.catalog().command_catalog(),
            command_completions: session.catalog().command_completions(),
            model_specs: session.catalog().available_models(),
            registered_plugins,
            session_choices: Vec::new(),
            session_choices_source,
            active_workspace_preset,
            tree_choices,
            fork_choices,
            login_providers: Vec::new(),
            logout_providers: Vec::new(),
            command_palette: RefCell::new(SelectionList::default()),
            dismissed_completion: None,
            view_stack: Vec::new(),
            view_selection: RefCell::new(SelectionList::default()),
            selector_state: SelectorState::default(),
            streaming_assistant,
            awaiting_assistant,
            working_started_at: snapshot.agent.is_running.then(Instant::now),
            tool_started_at: HashMap::new(),
            bash_line,
            provider: snapshot.agent.provider_id.to_string(),
            model: snapshot.agent.model_id.to_string(),
            thinking: snapshot.agent.thinking_level.as_str().to_string(),
            cwd: cwd_path.display().to_string(),
            session_name: snapshot.name.clone(),
            session_tokens,
            session_usage,
            latest_cache_hit_rate,
            git_branch,
            context_tokens,
            last_context_messages: Some(Arc::clone(&snapshot.agent.messages)),
            is_running: snapshot.agent.is_running,
            compacting,
            tools_expanded: false,
            hide_thinking_block: false,
            item_expanded_overrides: HashMap::new(),
            overrides_revision: 0,
            tool_edit_previews: HashMap::new(),
            pending_edit_preview_jobs: Vec::new(),
            async_edit_previews: false,
            presenters,
            tui_registry,
            runtime_env,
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
            activities,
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
            scroll_input: ScrollInputNormalizer::for_terminal(),
            screen_selection: None,
            search: super::search::TranscriptSearchState::default(),
            image_cache: RefCell::new(HashMap::new()),
            trust_prompt: None,
            pending_auth: None,
            login_dialog: None,
            pending_host_op: None,
            epoch: 1,
            quit: false,
        };
        if app.tui_registry.has_tui_event_listeners() {
            let entries = super::ratatui_host::build_transcript_entries(&app);
            let now_ms = chrono::Utc::now().timestamp_millis();
            let effects = app.tui_registry.dispatch_tui_event(
                pi_plugin::ratatui::TuiLifecycleEvent::SessionLoaded {
                    session_entries: &loaded_session_views,
                    entries: &entries,
                },
                now_ms,
            );
            app.pending_tui_effects.extend(effects);
        }
        app
    }

    pub(in crate::tui) fn rebind_session(
        &mut self,
        session: &AgentSession,
        snapshot: &AgentSessionSnapshot,
        agent_dir: &Path,
        project_trusted: bool,
        terminal_appearance: TerminalAppearance,
        scope: SessionRebindScope,
    ) {
        let extension_surface = std::mem::take(&mut self.extension_surface);
        let tools_expanded = self.tools_expanded;
        let fullscreen = self.fullscreen;
        let has_terminal_background = self.has_terminal_background.get();
        let terminal_colors = self.terminal_colors.get();
        let mut next = app_for_session(
            session,
            snapshot,
            agent_dir,
            project_trusted,
            terminal_appearance,
        );
        next.extension_surface = extension_surface;
        next.async_edit_previews = true;
        next.tools_expanded = tools_expanded;
        next.fullscreen = fullscreen;
        next.has_terminal_background.set(has_terminal_background);
        next.terminal_colors.set(terminal_colors);

        match scope {
            SessionRebindScope::Replacement {
                epoch,
                status_override,
            } => {
                next.epoch = epoch;
                next.status =
                    status_override.unwrap_or_else(|| "Session generation replaced".to_string());
            }
            SessionRebindScope::LagRecovery => {
                next.input = std::mem::take(&mut self.input);
                next.input_history = std::mem::take(&mut self.input_history);
                next.epoch = self.epoch;
                next.animation_frame = self.animation_frame;
                next.transcript_scroll.set(self.transcript_scroll.get());
                next.trust_prompt = self.trust_prompt.take();
                next.status = "Caught up after UI lag".to_string();
            }
            SessionRebindScope::TranscriptRefresh => {
                next.epoch = self.epoch;
                next.status = self.status.clone();
            }
        }

        *self = next;
    }

    pub(in crate::tui) fn persist_ui_setting(&self, update: pi_settings::UiSettingUpdate) {
        if let Some(agent_dir) = self.agent_dir.as_deref() {
            let _ = pi_settings::SettingsManager::new(agent_dir).set_ui_setting(update);
        }
    }

    pub(in crate::tui) fn flash(&mut self, message: impl Into<String>) {
        self.flash_toast = Some((message.into(), Instant::now() + FLASH_TOAST_DURATION));
    }

    /// Resolve a `data:image/...;base64,...` URI or local image path (relative to `self.cwd`)
    /// into `(mime_type, base64_data)` for inline terminal graphics, caching the result per URL.
    pub(in crate::tui) fn resolve_inline_image(&self, url: &str) -> Option<(String, String)> {
        if let Some(cached) = self.image_cache.borrow().get(url) {
            return cached.clone();
        }
        let resolved = load_inline_image(url, &self.cwd);
        self.image_cache
            .borrow_mut()
            .insert(url.to_string(), resolved.clone());
        resolved
    }

    pub(in crate::tui) fn active_flash(&self, now: Instant) -> Option<&str> {
        self.flash_toast
            .as_ref()
            .and_then(|(message, until)| (now < *until).then_some(message.as_str()))
    }

    pub(in crate::tui) fn ui_timer_deadline(&self) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        if let Some(until) = self.tui_next_repaint_at.get() {
            earliest = Some(earliest.map_or(until, |current| current.min(until)));
        }
        if let Some(until) = self.tui_effect_repaint_at {
            earliest = Some(earliest.map_or(until, |current| current.min(until)));
        }
        if let Some((_, until)) = &self.flash_toast {
            earliest = Some(earliest.map_or(*until, |current| current.min(*until)));
        }
        if !self.scrollbar_interaction.is_active()
            && let Some(until) = self.scrollbar_interaction.transient_visible_until
        {
            earliest = Some(earliest.map_or(until, |current| current.min(until)));
        }
        earliest
    }

    pub(in crate::tui) fn expire_ui_timers(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if let Some(until) = self.tui_next_repaint_at.get()
            && now >= until
        {
            self.tui_next_repaint_at.set(None);
            self.tui_ui_revision = self.tui_ui_revision.wrapping_add(1);
            changed = true;
        }
        if let Some(until) = self.tui_effect_repaint_at
            && now >= until
        {
            self.tui_effect_repaint_at = None;
            self.tui_ui_revision = self.tui_ui_revision.wrapping_add(1);
            changed = true;
        }
        if self
            .flash_toast
            .as_ref()
            .is_some_and(|(_, until)| now >= *until)
        {
            self.flash_toast = None;
            changed = true;
        }
        if self.scrollbar_interaction.expire(now) {
            changed = true;
        }
        changed
    }

    pub(in crate::tui) fn has_active_plugin_popover(&self) -> bool {
        self.plugin_overlay.as_ref().is_some_and(|overlay| {
            matches!(
                overlay.placement(),
                pi_plugin::ratatui::TuiOverlayPlacement::Popover { .. }
            )
        })
    }

    pub(in crate::tui) fn close_plugin_popover(&mut self, cancel: bool) -> bool {
        if !self.has_active_plugin_popover() {
            return false;
        }
        if let Some(mut overlay) = self.plugin_overlay.take()
            && cancel
        {
            overlay.cancel();
        }
        self.plugin_overlay_signal = None;
        self.last_plugin_popover_area.set(Rect::default());
        self.tui_ui_revision = self.tui_ui_revision.wrapping_add(1);
        true
    }

    pub(crate) fn active_theme(&self, appearance: TerminalAppearance) -> Arc<theme::Theme> {
        if let Some(theme) = &self.theme_override {
            if !self.quantize_256 {
                return Arc::clone(theme);
            }
            if let Some((source, quantized)) = self.theme_cache.borrow().quantized_override.as_ref()
                && Arc::ptr_eq(source, theme)
            {
                return Arc::clone(quantized);
            }
            let quantized = Arc::new(theme.quantized_256());
            self.theme_cache.borrow_mut().quantized_override =
                Some((Arc::clone(theme), Arc::clone(&quantized)));
            return quantized;
        }
        let key = SystemThemeCacheKey {
            appearance,
            has_terminal_background: self.has_terminal_background.get(),
            terminal_colors: self.terminal_colors.get(),
            quantize_256: self.quantize_256,
        };
        if let Some((cached_key, cached_theme)) = self.theme_cache.borrow().system.as_ref()
            && *cached_key == key
        {
            return Arc::clone(cached_theme);
        }
        let base = if !key.has_terminal_background {
            Arc::new(theme::Theme::system_ansi(appearance))
        } else if key.terminal_colors.background.is_some() {
            let input = super::system_theme::SystemThemeInput::from_terminal_colors(
                &key.terminal_colors,
                appearance,
            );
            Arc::new(super::system_theme::generate_system_theme(&input))
        } else {
            Arc::new(theme::Theme::system(appearance))
        };
        let resolved = if key.quantize_256 {
            Arc::new(base.quantized_256())
        } else {
            base
        };
        self.theme_cache.borrow_mut().system = Some((key, Arc::clone(&resolved)));
        resolved
    }

    pub(crate) fn effective_appearance(&self) -> TerminalAppearance {
        self.theme_override
            .as_ref()
            .map_or_else(|| self.appearance.get(), |theme| theme.appearance)
    }

    pub(crate) fn effective_markdown_appearance(
        &self,
        fallback_appearance: TerminalAppearance,
    ) -> crate::markdown::Appearance {
        if let Some(theme) = &self.theme_override {
            return match theme.appearance {
                TerminalAppearance::Light => crate::markdown::Appearance::Light,
                TerminalAppearance::Dark => crate::markdown::Appearance::Dark,
            };
        }
        if !self.has_terminal_background.get() {
            return crate::markdown::Appearance::Ansi;
        }
        match fallback_appearance {
            TerminalAppearance::Light => crate::markdown::Appearance::Light,
            TerminalAppearance::Dark => crate::markdown::Appearance::Dark,
        }
    }

    pub(crate) fn set_theme_by_name(&mut self, name: &str, appearance: TerminalAppearance) {
        let trimmed = name.trim();
        let cwd_path = PathBuf::from(&self.cwd);
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(theme::SYSTEM_THEME_NAME) {
            self.theme_override = None;
            self.theme_file_stamp = None;
            self.ui_settings.theme_name = theme::SYSTEM_THEME_NAME.to_string();
        } else {
            let is_auto_pair = theme::parse_auto_theme_setting(trimmed).is_some();
            let resolved = theme::Theme::resolve(
                Some(trimmed),
                appearance,
                self.agent_dir.as_deref(),
                Some(&cwd_path),
                self.ui_settings.project_trusted,
                &self.ui_settings.extra_themes,
            );
            self.theme_file_stamp = resolved
                .source_path
                .as_deref()
                .and_then(theme::ThemeFileStamp::capture);
            self.ui_settings.theme_name = if is_auto_pair {
                trimmed.to_string()
            } else {
                resolved.name.clone()
            };
            self.theme_override =
                if resolved.name.eq_ignore_ascii_case(theme::SYSTEM_THEME_NAME) && !is_auto_pair {
                    None
                } else {
                    Some(Arc::new(resolved))
                };
        }
        self.theme_revision = self.theme_revision.wrapping_add(1);
    }

    /// Re-apply live terminal color/appearance changes (e.g. DEC mode 2031 or late OSC replies).
    pub(crate) fn on_terminal_colors_changed(
        &mut self,
        colors: super::system_theme::TerminalColors,
        appearance: TerminalAppearance,
    ) {
        self.terminal_colors.set(colors);
        self.has_terminal_background
            .set(colors.background.is_some());
        self.appearance.set(appearance);
        if theme::parse_auto_theme_setting(&self.ui_settings.theme_name).is_some() {
            let pair = self.ui_settings.theme_name.clone();
            self.set_theme_by_name(&pair, appearance);
        } else {
            self.theme_revision = self.theme_revision.wrapping_add(1);
        }
    }

    /// Hot-reload active custom theme JSON if its on-disk stamp changed.
    pub(crate) fn poll_theme_file_reload(&mut self) -> bool {
        let Some(stamp) = &self.theme_file_stamp else {
            return false;
        };
        let Some(current) = theme::ThemeFileStamp::capture(&stamp.path) else {
            return false;
        };
        if current == *stamp {
            return false;
        }
        let name = self.ui_settings.theme_name.clone();
        self.set_theme_by_name(&name, self.appearance.get());
        true
    }

    pub(crate) fn refresh_available_themes(&mut self) {
        let cwd_path = PathBuf::from(&self.cwd);
        self.available_themes = theme::available_theme_names(
            self.agent_dir.as_deref(),
            Some(&cwd_path),
            self.ui_settings.project_trusted,
            &self.ui_settings.extra_themes,
        );
    }

    pub(crate) fn expand_key_hint(&self) -> String {
        self.keybindings
            .key_text(keybindings::AppAction::ToolsExpand)
    }

    pub(crate) fn item_expanded(&self, index: usize) -> bool {
        self.item_expanded_overrides
            .get(&index)
            .copied()
            .unwrap_or(self.tools_expanded)
    }

    pub(crate) fn thinking_hidden(&self, index: usize) -> bool {
        self.item_expanded_overrides
            .get(&index)
            .map(|expanded| !expanded)
            .unwrap_or(self.hide_thinking_block)
    }

    pub(in crate::tui) fn is_item_expandable_card(&self, index: usize) -> bool {
        let Some(item) = self.transcript.get(index) else {
            return false;
        };
        match item {
            TranscriptItem::Tool { name, .. } => !matches!(name.as_str(), "edit" | "hashline_edit"),
            TranscriptItem::Shell { .. }
            | TranscriptItem::CompactionSummary { .. }
            | TranscriptItem::BranchSummary { .. }
            | TranscriptItem::SkillInvocation { .. } => true,
            TranscriptItem::Custom {
                entry,
                message: true,
                ..
            } => self.presenters.is_custom_message_collapsible(
                entry
                    .get("customType")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(""),
                entry,
            ),
            _ => false,
        }
    }

    pub(in crate::tui) fn is_assistant_thinking_row_expandable(
        &self,
        index: usize,
        rel_line: usize,
        has_tui_spots: bool,
    ) -> bool {
        if has_tui_spots {
            return false;
        }
        let Some(TranscriptItem::Assistant { thinking, text, .. }) = self.transcript.get(index)
        else {
            return false;
        };
        if thinking.trim().is_empty() {
            return false;
        }
        text.trim().is_empty() || (self.thinking_hidden(index) && rel_line == 0)
    }

    pub(crate) fn toggle_item_expansion(&mut self, index: usize) -> bool {
        let Some(item) = self.transcript.get(index) else {
            return false;
        };
        let next = match item {
            TranscriptItem::Assistant { thinking, .. } if !thinking.trim().is_empty() => {
                self.thinking_hidden(index)
            }
            TranscriptItem::Tool { name, .. }
                if !matches!(name.as_str(), "edit" | "hashline_edit") =>
            {
                !self.item_expanded(index)
            }
            TranscriptItem::Shell { .. }
            | TranscriptItem::CompactionSummary { .. }
            | TranscriptItem::BranchSummary { .. }
            | TranscriptItem::SkillInvocation { .. } => !self.item_expanded(index),
            TranscriptItem::Custom {
                entry,
                message: true,
                ..
            } if self.presenters.is_custom_message_collapsible(
                entry
                    .get("customType")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(""),
                entry,
            ) =>
            {
                !self.item_expanded(index)
            }
            _ => return false,
        };
        self.item_expanded_overrides.insert(index, next);
        self.overrides_revision = self.overrides_revision.wrapping_add(1);
        true
    }

    fn record_usage_delta(&mut self, usage: &pi_core::Usage) {
        self.session_usage.input = self.session_usage.input.saturating_add(usage.input);
        self.session_usage.output = self.session_usage.output.saturating_add(usage.output);
        self.session_usage.cache_read = self
            .session_usage
            .cache_read
            .saturating_add(usage.cache_read);
        self.session_usage.cache_write = self
            .session_usage
            .cache_write
            .saturating_add(usage.cache_write);
        self.session_usage.total_tokens = self
            .session_usage
            .input
            .saturating_add(self.session_usage.output)
            .saturating_add(self.session_usage.cache_read)
            .saturating_add(self.session_usage.cache_write);
        self.session_usage.cost.input += usage.cost.input;
        self.session_usage.cost.output += usage.cost.output;
        self.session_usage.cost.cache_read += usage.cost.cache_read;
        self.session_usage.cost.cache_write += usage.cost.cache_write;
        self.session_usage.cost.total += usage.cost.total;
    }

    fn maybe_compute_edit_preview(
        &mut self,
        id: &ToolCallId,
        tool_name: &str,
        args: &serde_json::Value,
    ) {
        if !matches!(tool_name, "edit" | "hashline_edit") {
            return;
        }
        let args_key = serde_json::to_string(args).unwrap_or_default();
        if self
            .tool_edit_previews
            .get(id)
            .is_some_and(|entry| entry.args_key == args_key)
        {
            return;
        }
        if self.async_edit_previews {
            let cleared_previous = self
                .tool_edit_previews
                .insert(
                    id.clone(),
                    ToolEditPreviewEntry {
                        args_key: args_key.clone(),
                        preview: None,
                    },
                )
                .and_then(|previous| previous.preview)
                .is_some();
            if cleared_previous {
                self.overrides_revision = self.overrides_revision.wrapping_add(1);
            }
            self.pending_edit_preview_jobs.push(EditPreviewJob {
                epoch: self.epoch,
                tool_call_id: id.clone(),
                tool_name: tool_name.to_owned(),
                cwd: PathBuf::from(&self.cwd),
                args: args.clone(),
                args_key,
            });
            return;
        }
        let cwd = Path::new(&self.cwd);
        if let Some(preview) = compute_tool_edit_preview(tool_name, cwd, args) {
            self.tool_edit_previews.insert(
                id.clone(),
                ToolEditPreviewEntry {
                    args_key,
                    preview: Some(preview),
                },
            );
            self.overrides_revision = self.overrides_revision.wrapping_add(1);
        }
    }

    /// Reduce one semantic UI message into application state.
    ///
    /// Terminal input is routed by the controller; runtime notifications enter
    /// through this message seam so the event loop does not mutate view state
    /// field-by-field.
    pub(in crate::tui) fn update(&mut self, message: AppMessage) {
        match message {
            AppMessage::SessionEvent { event, snapshot } => {
                self.screen_selection = None;
                self.apply_session_event(*event);
                self.sync_snapshot(&snapshot);
            }
            AppMessage::EffectCompleted(done) if done.epoch == self.epoch => {
                self.awaiting_assistant = false;
                match done.status {
                    Ok(status) if status.contains('\n') => {
                        self.transcript.push(TranscriptItem::Notice(status));
                        self.status = "Ready".to_string();
                    }
                    Ok(status) => self.status = status,
                    Err(error) => self.status = format!("Error: {error}"),
                }
            }
            AppMessage::EffectCompleted(_) => {}
            AppMessage::EditPreviewCompleted(done) if done.epoch == self.epoch => {
                match done.preview {
                    Some(preview) => {
                        if let Some(entry) = self.tool_edit_previews.get_mut(&done.tool_call_id)
                            && entry.args_key == done.args_key
                        {
                            entry.preview = Some(preview);
                            self.overrides_revision = self.overrides_revision.wrapping_add(1);
                        }
                    }
                    None => {
                        if self
                            .tool_edit_previews
                            .get(&done.tool_call_id)
                            .is_some_and(|entry| {
                                entry.args_key == done.args_key && entry.preview.is_none()
                            })
                        {
                            self.tool_edit_previews.remove(&done.tool_call_id);
                        }
                    }
                }
            }
            AppMessage::EditPreviewCompleted(_) => {}
            AppMessage::TrustRequested(request) => {
                self.screen_selection = None;
                self.trust_prompt = Some(request.into());
                self.status = "Choose project trust".to_string();
            }
            AppMessage::AnimationTick => self.advance_animation(),
            AppMessage::Quit => self.quit = true,
        }
    }

    pub(in crate::tui) fn ensure_session_choices(&mut self) {
        if let Some((path, cwd)) = self.session_choices_source.clone()
            && self.session_choices.is_empty()
        {
            self.session_choices = discover_session_choices_for_workspace(
                &path,
                &cwd,
                self.active_workspace_preset.as_deref(),
                false,
            );
        }
    }

    pub(in crate::tui) fn refresh_session_choices(&mut self, all_folders: bool) {
        if let Some((path, cwd)) = self.session_choices_source.clone() {
            self.session_choices = discover_session_choices_for_workspace(
                &path,
                &cwd,
                self.active_workspace_preset.as_deref(),
                all_folders,
            );
        }
    }

    pub(in crate::tui) fn sync_snapshot(&mut self, snapshot: &AgentSessionSnapshot) {
        self.queue = snapshot.queue.clone();
        self.provider = snapshot.agent.provider_id.to_string();
        self.model = snapshot.agent.model_id.to_string();
        self.thinking = snapshot.agent.thinking_level.as_str().to_string();
        self.session_name = snapshot.name.clone();
        if self.context_tokens.is_some()
            && !self
                .last_context_messages
                .as_ref()
                .is_some_and(|previous| Arc::ptr_eq(previous, &snapshot.agent.messages))
        {
            let estimate = latest_context_usage(&snapshot.agent.messages);
            self.context_tokens = Some(estimate.tokens);
            self.last_context_messages = Some(Arc::clone(&snapshot.agent.messages));
        }
        self.is_running = snapshot.agent.is_running;
        self.compacting = snapshot.compaction.is_some();
        self.activities.sync_from_snapshot(&snapshot.activities);
        if !self.is_running {
            self.awaiting_assistant = false;
            self.working_started_at = None;
        }
    }

    pub(in crate::tui) fn clear_transcript(&mut self) {
        self.transcript.clear();
        self.transcript_meta.clear();
        self.hovered_tui_spot = None;
        self.hovered_pointer_shape = super::terminal::PointerShape::Default;
        self.tui_next_repaint_at.set(None);
        if self.tui_registry.has_tui_event_listeners() {
            let effects = self.tui_registry.dispatch_tui_event(
                pi_plugin::ratatui::TuiLifecycleEvent::Reset(
                    pi_plugin::ratatui::TuiResetReason::Clear,
                ),
                chrono::Utc::now().timestamp_millis(),
            );
            self.pending_tui_effects.extend(effects);
        }
        self.tui_ui_revision = self.tui_ui_revision.wrapping_add(1);
        self.item_expanded_overrides.clear();
        self.tool_edit_previews.clear();
        self.pending_edit_preview_jobs.clear();
        self.overrides_revision = self.overrides_revision.wrapping_add(1);
        self.streaming_assistant = None;
        self.awaiting_assistant = false;
        self.working_started_at = None;
        self.bash_line = None;
        self.transcript_scroll.set(TranscriptScroll::new());
        self.screen_selection = None;
    }

    pub(in crate::tui) fn transcript_scroll_max(&self) -> Option<usize> {
        self.transcript_scroll.get().last_max_scroll()
    }

    pub(in crate::tui) fn transcript_scroll_top(&self, max_scroll: usize) -> usize {
        self.transcript_scroll.get().resolve_scroll_top(max_scroll)
    }

    pub(in crate::tui) fn sync_transcript_scroll(&self, max_scroll: usize) -> usize {
        let mut scroll = self.transcript_scroll.get();
        let top = scroll.sync_layout(max_scroll);
        self.transcript_scroll.set(scroll);
        top
    }

    pub(in crate::tui) fn clear_transcript_scroll_bounds(&self) {
        let mut scroll = self.transcript_scroll.get();
        scroll.clear_layout_bounds();
        self.transcript_scroll.set(scroll);
    }

    pub(in crate::tui) fn scroll_transcript_up(&mut self, lines: usize) -> bool {
        let mut scroll = self.transcript_scroll.get();
        let changed = scroll.scroll_up(lines);
        self.transcript_scroll.set(scroll);
        changed
    }

    pub(in crate::tui) fn scroll_transcript_down(&mut self, lines: usize) -> bool {
        let mut scroll = self.transcript_scroll.get();
        let changed = scroll.scroll_down(lines);
        self.transcript_scroll.set(scroll);
        changed
    }

    pub(in crate::tui) fn scroll_transcript_to(
        &mut self,
        target_top: usize,
        max_scroll: usize,
        disable_follow: bool,
    ) -> bool {
        let mut scroll = self.transcript_scroll.get();
        let changed = scroll.scroll_to(target_top, max_scroll, disable_follow);
        self.transcript_scroll.set(scroll);
        changed
    }

    pub(in crate::tui) fn scroll_transcript_to_end(&mut self) {
        let mut scroll = self.transcript_scroll.get();
        scroll.scroll_to_end();
        self.transcript_scroll.set(scroll);
    }

    pub(in crate::tui) fn note_transcript_click_anchor(
        &mut self,
        old_scroll: usize,
        clicked_line: usize,
        viewport_height: usize,
    ) {
        let mut scroll = self.transcript_scroll.get();
        scroll.note_click_expand_anchor(old_scroll, clicked_line, viewport_height);
        self.transcript_scroll.set(scroll);
    }

    #[cfg(test)]
    pub(in crate::tui) fn is_transcript_following_end(&self) -> bool {
        self.transcript_scroll.get().is_following_end()
    }

    #[cfg(test)]
    pub(in crate::tui) fn transcript_scroll_from_bottom(&self) -> usize {
        self.transcript_scroll.get().offset_from_bottom()
    }

    pub(in crate::tui) fn active_bottom_view(&self) -> Option<BottomPaneView> {
        self.view_stack.last().copied()
    }

    pub(in crate::tui) fn thinking_choices(&self) -> Vec<ThinkingChoice> {
        let Some(model) = self.model_specs.iter().find(|model| {
            model.provider.as_str() == self.provider && model.id.as_str() == self.model
        }) else {
            return THINKING_CHOICES.to_vec();
        };
        if !model.reasoning {
            return vec![THINKING_CHOICES[0]];
        }
        THINKING_CHOICES
            .iter()
            .copied()
            .filter(|choice| model.supports_thinking_level(choice.level))
            .collect()
    }

    pub(in crate::tui) fn push_bottom_view(&mut self, view: BottomPaneView) {
        self.view_stack.push(view);
        self.view_selection.get_mut().reset();
    }

    pub(in crate::tui) fn pop_bottom_view(&mut self) {
        self.view_stack.pop();
        self.view_selection.get_mut().reset();
    }

    pub(in crate::tui) fn refresh_auth_choices(&mut self, agent_dir: &Path) -> Result<(), String> {
        self.login_providers = auth::login_provider_catalog(agent_dir)?;
        self.logout_providers = auth::logout_provider_catalog(agent_dir)?;
        Ok(())
    }

    pub(in crate::tui) fn has_active_animation(&self) -> bool {
        self.screen_selection.is_none()
            && (self.working_started_at.is_some()
                || self.awaiting_assistant
                || self.activities.has_spinning()
                || self.extension_surface.has_spinning_presentation()
                || self
                    .login_dialog
                    .as_ref()
                    .is_some_and(|d| matches!(d.step, super::login_dialog::LoginStep::Waiting(_)))
                || self.streaming_assistant.is_some_and(|index| {
                    matches!(
                        self.transcript.get(index),
                        Some(TranscriptItem::Assistant {
                            streaming: true,
                            ..
                        })
                    )
                }))
    }

    pub(in crate::tui) fn advance_animation(&mut self) {
        self.animation_frame = (self.animation_frame + 1) % ACTIVITY_FRAME_COUNT;
    }

    pub(in crate::tui) fn working_elapsed_seconds(&self) -> u64 {
        self.working_started_at
            .map_or(0, |started_at| started_at.elapsed().as_secs())
    }

    pub(in crate::tui) fn apply_session_event(&mut self, event: AgentSessionEvent) {
        match event {
            AgentSessionEvent::Agent(event) => {
                if self.tui_registry.has_tui_event_listeners() {
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    let effects = self.tui_registry.dispatch_tui_event(
                        pi_plugin::ratatui::TuiLifecycleEvent::Agent(event.as_ref()),
                        now_ms,
                    );
                    self.pending_tui_effects.extend(effects);
                }
                self.apply_agent_event(*event);
            }
            AgentSessionEvent::AgentEnd { messages, .. } => {
                let agent_event = AgentEvent::AgentEnd { messages };
                if self.tui_registry.has_tui_event_listeners() {
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    let effects = self.tui_registry.dispatch_tui_event(
                        pi_plugin::ratatui::TuiLifecycleEvent::Agent(&agent_event),
                        now_ms,
                    );
                    self.pending_tui_effects.extend(effects);
                }
                self.apply_agent_event(agent_event);
            }
            AgentSessionEvent::AgentSettled { .. } => {
                let now_ms = chrono::Utc::now().timestamp_millis();
                self.awaiting_assistant = false;
                self.working_started_at = None;
                if let Some(index) = self.streaming_assistant.take()
                    && let Some(TranscriptItem::Assistant { streaming, .. }) =
                        self.transcript.get_mut(index)
                {
                    *streaming = false;
                }
                self.is_running = false;
                if self.tui_registry.has_tui_event_listeners() {
                    let entries = super::ratatui_host::build_transcript_entries(self);
                    let effects = self.tui_registry.dispatch_tui_event(
                        pi_plugin::ratatui::TuiLifecycleEvent::AgentSettled {
                            aborted: false,
                            entries: &entries,
                        },
                        now_ms,
                    );
                    self.pending_tui_effects.extend(effects);
                }
                self.status = "Ready".to_string();
            }
            AgentSessionEvent::QueueUpdate {
                steering,
                follow_up,
                items,
                ..
            } => {
                self.queue = QueueSnapshot {
                    steering,
                    follow_up,
                    items,
                };
            }
            AgentSessionEvent::CompactionStart { .. } => {
                self.awaiting_assistant = false;
                self.compacting = true;
                self.status = "Compacting context…".to_string();
            }
            AgentSessionEvent::CompactionEnd {
                result,
                aborted,
                error_message,
                ..
            } => {
                self.compacting = false;
                if result.is_some() && !aborted {
                    self.context_tokens = None;
                }
                self.status = error_message.unwrap_or_else(|| "Compaction complete".to_string());
            }
            AgentSessionEvent::EntryAppended { entry, .. } => {
                let is_custom_role_message = matches!(
                    entry.entry.as_ref(),
                    SessionEntry::Message(msg) if msg.message.role() == "custom"
                );
                if is_custom_role_message
                    || matches!(
                        entry.entry.as_ref(),
                        SessionEntry::Custom(_)
                            | SessionEntry::CustomMessage(_)
                            | SessionEntry::Compaction(_)
                            | SessionEntry::BranchSummary(_)
                    )
                {
                    push_history_record_with_meta(
                        &mut self.transcript,
                        &mut self.transcript_meta,
                        &entry,
                    );
                }
                if let SessionEntry::Message(msg_entry) = entry.entry.as_ref() {
                    if let Some(display) = msg_entry.message.display_text()
                        && let Some(Message::User(user)) = msg_entry.message.as_standard()
                        && let Some((name, content, user_message)) =
                            parse_skill_block(&user_text(&user.content))
                        && let Some(pos) = self.transcript.iter().rposition(
                            |item| matches!(item, TranscriptItem::User(text) if text == display),
                        )
                    {
                        let had_user = user_message.is_some();
                        let ts = (user.timestamp_ms > 0)
                            .then_some(user.timestamp_ms)
                            .or_else(|| (entry.timestamp_ms > 0).then_some(entry.timestamp_ms));
                        let mut replacement =
                            vec![TranscriptItem::SkillInvocation { name, content }];
                        if let Some(msg) = user_message {
                            replacement.push(TranscriptItem::User(msg));
                        }
                        let shift = replacement.len().saturating_sub(1);
                        self.transcript.splice(pos..=pos, replacement);
                        if shift > 0 {
                            let shifted: HashMap<usize, TranscriptItemMeta> = self
                                .transcript_meta
                                .drain()
                                .map(|(k, v)| (if k > pos { k + shift } else { k }, v))
                                .collect();
                            self.transcript_meta = shifted;
                        }
                        self.transcript_meta.insert(
                            pos,
                            TranscriptItemMeta {
                                timestamp_ms: ts,
                                skill_has_trailing_user: had_user,
                                ..Default::default()
                            },
                        );
                        self.overrides_revision = self.overrides_revision.wrapping_add(1);
                    }
                    if let Some(Message::Assistant(assistant)) = msg_entry.message.as_standard() {
                        let prompt_tokens = assistant.usage.input
                            + assistant.usage.cache_read
                            + assistant.usage.cache_write;
                        self.latest_cache_hit_rate = (prompt_tokens > 0).then(|| {
                            (assistant.usage.cache_read as f64 / prompt_tokens as f64) * 100.0
                        });
                    }
                }
                if let Some(usage) = pi_session::session_entry_usage(&entry.entry) {
                    self.record_usage_delta(usage);
                }
                self.session_tokens = self
                    .session_tokens
                    .saturating_add(session_entry_token_usage(&entry.entry));
                if self.tui_registry.has_tui_event_listeners()
                    && let Some(view) = super::ratatui_host::session_record_to_entry_view(&entry)
                {
                    let entries = super::ratatui_host::build_transcript_entries(self);
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    let effects = self.tui_registry.dispatch_tui_event(
                        pi_plugin::ratatui::TuiLifecycleEvent::EntryAppended {
                            entry: &view,
                            entries: &entries,
                        },
                        now_ms,
                    );
                    self.pending_tui_effects.extend(effects);
                }
            }
            AgentSessionEvent::UsageRecorded { usage } => {
                self.record_usage_delta(&usage);
                self.session_tokens = self
                    .session_tokens
                    .saturating_add(usage.input)
                    .saturating_add(usage.output)
                    .saturating_add(usage.cache_read)
                    .saturating_add(usage.cache_write);
            }
            AgentSessionEvent::ThinkingLevelChanged { level } => {
                self.status = format!("Thinking: {}", level.as_str());
            }
            AgentSessionEvent::BashExecutionStart {
                command,
                exclude_from_context,
                ..
            } => {
                self.awaiting_assistant = false;
                self.transcript.push(TranscriptItem::Shell {
                    command,
                    output: String::new(),
                    excluded_from_context: exclude_from_context,
                    state: ShellState::Running,
                });
                self.bash_line = Some(self.transcript.len() - 1);
                self.status = "Shell running… Esc cancels".to_string();
            }
            AgentSessionEvent::BashExecutionUpdate { delta, .. } => {
                if let Some(index) = self.bash_line
                    && let Some(TranscriptItem::Shell { output, .. }) =
                        self.transcript.get_mut(index)
                {
                    output.push_str(&delta);
                }
            }
            AgentSessionEvent::BashExecutionEnd {
                result,
                error_message,
                ..
            } => {
                if let Some(index) = self.bash_line.take()
                    && let Some(TranscriptItem::Shell { output, state, .. }) =
                        self.transcript.get_mut(index)
                {
                    if let Some(error) = error_message.as_ref() {
                        *state = ShellState::Failed(error.clone());
                    } else if let Some(result) = result.as_ref() {
                        *output = result.output.clone();
                        *state = ShellState::Finished {
                            exit_code: result.exit_code,
                            cancelled: result.cancelled,
                            timed_out: result.timed_out,
                            truncated: result.truncated,
                        };
                    }
                }
                self.git_branch = footer::detect_git_branch(Path::new(&self.cwd));
                self.status = error_message.unwrap_or_else(|| "Shell complete".to_string());
            }
            AgentSessionEvent::SessionInfoChanged { name } => {
                self.session_name = name.clone();
                self.status = name.map_or_else(
                    || "Session name cleared".to_string(),
                    |name| format!("Session: {name}"),
                );
            }
            AgentSessionEvent::PluginNotice { level, message } => {
                self.status.clone_from(&message);
                let idx = self.transcript.len();
                self.transcript.push(TranscriptItem::Notice(message));
                self.transcript_meta.insert(
                    idx,
                    TranscriptItemMeta {
                        is_error: matches!(level, pi_plugin::NoticeLevel::Error),
                        ..Default::default()
                    },
                );
            }
            AgentSessionEvent::ActivityUpdated { activity } => {
                self.activities.upsert(activity);
            }
            AgentSessionEvent::ActivityRemoved { id } => {
                self.activities.remove(&id);
            }
            _ => {}
        }
    }

    pub(in crate::tui) fn apply_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::AgentStart => {
                self.awaiting_assistant = true;
                self.working_started_at.get_or_insert_with(Instant::now);
                self.is_running = true;
                self.status = "Agent running… Esc stops".to_string();
            }
            AgentEvent::MessageStart { message } => match message {
                Message::System(_) => {}
                Message::User(user) => {
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    let ts = (user.timestamp_ms > 0)
                        .then_some(user.timestamp_ms)
                        .or(Some(now_ms));
                    let idx = self.transcript.len();
                    self.transcript
                        .push(TranscriptItem::User(user_text(&user.content)));
                    self.transcript_meta.insert(
                        idx,
                        TranscriptItemMeta {
                            timestamp_ms: ts,
                            ..Default::default()
                        },
                    );
                }
                Message::Assistant(assistant) => {
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    self.awaiting_assistant = false;
                    let idx = self.transcript.len();
                    self.transcript.push(TranscriptItem::Assistant {
                        thinking: String::new(),
                        text: String::new(),
                        segments: Vec::new(),
                        streaming: true,
                        error: None,
                    });
                    let mut meta = assistant_meta(&assistant);
                    if meta.timestamp_ms.is_none() {
                        meta.timestamp_ms = Some(now_ms);
                    }
                    if meta.provider.is_none() && !self.provider.is_empty() {
                        meta.provider = Some(self.provider.clone());
                    }
                    if meta.model.is_none() && !self.model.is_empty() {
                        meta.model = Some(self.model.clone());
                    }
                    self.transcript_meta.insert(idx, meta);
                    self.streaming_assistant = Some(idx);
                }
                Message::ToolResult(_) => {}
                // Custom messages are rendered from EntryAppended, including
                // messages added without a provider turn. One event owns insertion.
                Message::Custom(_) => {}
            },
            AgentEvent::MessageUpdate { stream, update } => {
                if let StreamEvent::TextDelta { delta, .. } = update.as_ref()
                    && let Some(index) = self.streaming_assistant
                    && let Some(TranscriptItem::Assistant {
                        text: current,
                        segments,
                        streaming,
                        ..
                    }) = self.transcript.get_mut(index)
                {
                    current.push_str(delta);
                    if let Some(AssistantSegment::Text(seg)) = segments.last_mut() {
                        seg.push_str(delta);
                    } else {
                        segments.push(AssistantSegment::Text(delta.clone()));
                    }
                    *streaming = true;
                }
                if let StreamEvent::ThinkingDelta { delta, .. } = update.as_ref()
                    && let Some(index) = self.streaming_assistant
                    && let Some(TranscriptItem::Assistant {
                        thinking, segments, ..
                    }) = self.transcript.get_mut(index)
                {
                    thinking.push_str(delta);
                    if let Some(AssistantSegment::Thinking(seg)) = segments.last_mut() {
                        seg.push_str(delta);
                    } else {
                        segments.push(AssistantSegment::Thinking(delta.clone()));
                    }
                }
                if matches!(
                    update.as_ref(),
                    StreamEvent::ToolCallStart { .. }
                        | StreamEvent::ToolCallDelta { .. }
                        | StreamEvent::ToolCallEnd { .. }
                ) && let Some(message) = stream.snapshot()
                {
                    for call in message.tool_calls() {
                        let arguments =
                            serde_json::from_str(call.arguments.get()).unwrap_or_default();
                        self.upsert_tool(
                            call.id.clone(),
                            call.name.clone(),
                            summarize_tool_args(&arguments),
                            format_tool_input(&arguments),
                            None,
                            ToolState::Pending,
                        );
                    }
                }
            }
            AgentEvent::MessageEnd {
                message: Message::Assistant(message),
            } => {
                if !matches!(message.stop_reason, StopReason::Aborted | StopReason::Error)
                    && pi_session::calculate_context_tokens(&message.usage) > 0
                {
                    self.context_tokens = Some(assistant_context_usage(&message));
                }
                let text = assistant_text(&Message::Assistant(message.clone())).unwrap_or_default();
                let thinking = thinking_text(&message.content);
                let segments = assistant_segments(&message.content);
                let error = assistant_error(&message);
                let final_meta = assistant_meta(&message);
                if let Some(index) = self.streaming_assistant.take() {
                    if text.trim().is_empty()
                        && thinking.is_empty()
                        && error.is_none()
                        && index + 1 == self.transcript.len()
                    {
                        self.transcript.pop();
                        self.transcript_meta.remove(&index);
                    } else if let Some(TranscriptItem::Assistant {
                        text: current,
                        streaming,
                        error: current_error,
                        thinking: current_thinking,
                        segments: current_segments,
                    }) = self.transcript.get_mut(index)
                    {
                        *current = text;
                        *current_thinking = thinking;
                        *current_segments = segments;
                        *streaming = false;
                        *current_error = error;
                        self.transcript_meta.insert(index, final_meta);
                    }
                } else if !text.trim().is_empty() || !thinking.is_empty() || error.is_some() {
                    let idx = self.transcript.len();
                    self.transcript.push(TranscriptItem::Assistant {
                        thinking,
                        text,
                        segments,
                        streaming: false,
                        error,
                    });
                    self.transcript_meta.insert(idx, final_meta);
                }
                for call in message.tool_calls() {
                    let arguments = serde_json::from_str(call.arguments.get()).unwrap_or_default();
                    self.maybe_compute_edit_preview(&call.id, &call.name, &arguments);
                    self.upsert_tool(
                        call.id,
                        call.name,
                        summarize_tool_args(&arguments),
                        format_tool_input(&arguments),
                        None,
                        ToolState::Pending,
                    );
                }
            }
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => {
                self.awaiting_assistant = false;
                self.tool_started_at
                    .insert(tool_call_id.clone(), Instant::now());
                let args = serde_json::from_str(args.get()).unwrap_or_default();
                self.maybe_compute_edit_preview(&tool_call_id, &tool_name, &args);
                self.upsert_tool(
                    tool_call_id,
                    tool_name.clone(),
                    summarize_tool_args(&args),
                    format_tool_input(&args),
                    None,
                    ToolState::Running,
                );
                self.status = format!("Running {tool_name}…");
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
                ..
            } => {
                let duration_ms = self
                    .tool_started_at
                    .remove(&tool_call_id)
                    .map(|started| started.elapsed().as_secs_f64() * 1_000.0);
                let state = if is_error {
                    ToolState::Failed(tool_result_text(&result))
                } else {
                    ToolState::Succeeded
                };
                self.upsert_tool(
                    tool_call_id.clone(),
                    tool_name.clone(),
                    None,
                    None,
                    Some(format_tool_result(&result)),
                    state,
                );
                self.set_tool_render_result(
                    &tool_call_id,
                    serde_json::json!({
                        "content": result.content,
                        "details": result.details,
                        "isError": is_error,
                        "durationMs": duration_ms,
                    }),
                );
                if matches!(tool_name.as_str(), "bash" | "powershell") {
                    self.git_branch = footer::detect_git_branch(Path::new(&self.cwd));
                }
                self.status = if is_error {
                    format!("{tool_name} failed")
                } else {
                    format!("{tool_name} complete")
                };
            }
            AgentEvent::AgentEnd { .. } => {
                self.awaiting_assistant = false;
                self.working_started_at = None;
                self.is_running = false;
            }
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                tool_name,
                args,
                partial_result,
            } => {
                let args = serde_json::from_str(args.get()).unwrap_or_default();
                self.upsert_tool(
                    tool_call_id.clone(),
                    tool_name.clone(),
                    summarize_tool_args(&args),
                    format_tool_input(&args),
                    Some(format_tool_result(&partial_result)),
                    ToolState::Running,
                );
                self.set_tool_render_result(
                    &tool_call_id,
                    serde_json::json!({
                        "content": partial_result.content,
                        "details": partial_result.details,
                    }),
                );
                self.status = format!("Running {tool_name}…");
            }
            AgentEvent::TurnStart => {
                self.awaiting_assistant = true;
            }
            AgentEvent::TurnEnd { .. } | AgentEvent::MessageEnd { .. } => {}
        }
    }

    fn upsert_tool(
        &mut self,
        id: ToolCallId,
        name: String,
        detail: Option<String>,
        input: Option<String>,
        output: Option<String>,
        state: ToolState,
    ) {
        if let Some(TranscriptItem::Tool {
            name: current_name,
            detail: current_detail,
            input: current_input,
            output: current_output,
            state: current_state,
            ..
        }) = self.transcript.iter_mut().rev().find(
            |item| matches!(item, TranscriptItem::Tool { id: current_id, .. } if current_id == &id),
        ) {
            *current_name = name;
            if detail.is_some() {
                *current_detail = detail;
            }
            if input.is_some() {
                *current_input = input;
            }
            if output.is_some() {
                *current_output = output;
            }
            *current_state = state;
            return;
        }
        self.transcript.push(TranscriptItem::Tool {
            render_result: None,
            id,
            name,
            detail,
            input,
            output,
            state,
        });
    }

    fn set_tool_render_result(&mut self, id: &ToolCallId, result: serde_json::Value) {
        if let Some(TranscriptItem::Tool { render_result, .. }) =
            self.transcript.iter_mut().rev().find(
                |item| matches!(item, TranscriptItem::Tool { id: current, .. } if current == id),
            )
        {
            *render_result = Some(result);
        }
    }
}

pub(in crate::tui) fn app_for_session(
    session: &AgentSession,
    snapshot: &AgentSessionSnapshot,
    agent_dir: &Path,
    project_trusted: bool,
    terminal_appearance: TerminalAppearance,
) -> App {
    let mut app = App::new(session, snapshot);
    app.agent_dir = Some(agent_dir.to_path_buf());
    app.appearance.set(terminal_appearance);
    app.keybindings = keybindings::KeybindingsManager::load(Some(agent_dir));
    let cwd = super::session_cwd(session);
    let (workspace_preset, _) =
        pi_coding::parse_workspace_preset_metadata(session.history().header().metadata.as_deref());
    app.ui_settings = settings_view::UiSettingsState::load_with_preset(
        agent_dir,
        &cwd,
        project_trusted,
        workspace_preset.as_deref(),
    );
    for discovered_theme in session.runtime_inventory().theme_paths() {
        if !app.ui_settings.extra_themes.contains(discovered_theme) {
            app.ui_settings.extra_themes.push(discovered_theme.clone());
        }
    }
    app.hide_thinking_block = app.ui_settings.hide_thinking_block;
    app.fullscreen = matches!(
        app.ui_settings.tui_mode,
        pi_settings::TuiModeSetting::Fullscreen
    );
    app.refresh_available_themes();
    let initial_theme = app.ui_settings.theme_name.clone();
    app.set_theme_by_name(&initial_theme, terminal_appearance);
    if let Err(error) = app.refresh_auth_choices(agent_dir) {
        app.status = format!("Could not read provider credentials: {error}");
    }
    app
}

fn load_inline_image(url: &str, cwd: &str) -> Option<(String, String)> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let trimmed = url.trim();
    if let Some(rest) = trimmed.strip_prefix("data:") {
        let (meta, b64) = rest.split_once(',')?;
        let mime = meta.strip_suffix(";base64")?;
        if !mime.starts_with("image/") || b64.is_empty() {
            return None;
        }
        return Some((mime.to_string(), b64.to_string()));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return None;
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        PathBuf::from(home).join(rest)
    } else {
        let path = PathBuf::from(trimmed);
        if path.is_absolute() {
            path
        } else {
            PathBuf::from(cwd).join(path)
        }
    };
    let mime = match expanded
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()?
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        _ => return None,
    };
    const MAX_INLINE_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
    let meta = std::fs::metadata(&expanded).ok()?;
    if !meta.is_file() || meta.len() > MAX_INLINE_IMAGE_BYTES {
        return None;
    }
    let bytes = std::fs::read(&expanded).ok()?;
    Some((mime.to_string(), STANDARD.encode(&bytes)))
}
