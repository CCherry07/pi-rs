//! Transcript layout middleware, widget renderers, lifecycle events, and reusable host services.

use std::any::Any;
use std::sync::Arc;

use ratatui_core::style::Color;
use ratatui_core::text::Line;

use crate::{
    ActivityLookup, AgentEvent, Environment, PresentationDensity, PresentationIconSet,
    SessionEntryView, ToolCallId,
};

use super::{
    DiffRenderRequest, MarkdownOpts, TuiEffect, TuiSpot, TuiSpotEvent, TuiSpotKey, TuiTheme,
};

/// Assistant text/thinking segment matching the host's transcript model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptAssistantSegment {
    Thinking(String),
    Text(String),
}

/// Execution state of a tool entry in the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptToolState {
    Pending,
    Running,
    Succeeded,
    Failed(String),
}

/// Execution state of a user shell command entry in the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptShellState {
    Running,
    Finished {
        exit_code: Option<i32>,
        cancelled: bool,
        timed_out: bool,
        truncated: bool,
    },
    Failed(String),
}

/// Semantic variant of one transcript entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptEntryKind {
    User {
        text: String,
    },
    Notice {
        text: String,
    },
    Custom {
        entry: serde_json::Value,
        fallback: String,
        is_message: bool,
    },
    Assistant {
        text: String,
        thinking: String,
        segments: Vec<TranscriptAssistantSegment>,
        streaming: bool,
        error: Option<String>,
    },
    Tool {
        id: ToolCallId,
        name: String,
        detail: Option<String>,
        input: Option<String>,
        output: Option<String>,
        render_result: Option<serde_json::Value>,
        state: TranscriptToolState,
        /// Wall-clock elapsed time since the tool started executing (if currently running).
        started_elapsed_ms: Option<u64>,
        /// Effective expansion state for this tool entry.
        expanded: bool,
        /// Optional streaming diff preview before tool completion (e.g. `edit` / `hashline_edit`).
        preview_diff: Option<String>,
        /// True when a JS extension or custom surface override owns this tool's presentation.
        has_extension_override: bool,
    },
    Shell {
        command: String,
        output: String,
        excluded_from_context: bool,
        state: TranscriptShellState,
    },
    CompactionSummary {
        tokens_before: u64,
        summary: String,
    },
    BranchSummary {
        summary: String,
    },
    SkillInvocation {
        name: String,
        content: String,
    },
}

/// Auxiliary metadata tracked per transcript entry (timestamps, model, usage, error flags).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct TranscriptEntryMeta {
    pub timestamp_ms: Option<i64>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub duration_ms: Option<u64>,
    pub output_tokens: Option<u64>,
    pub stop_reason: Option<String>,
    pub has_tool_calls: bool,
    pub is_error: bool,
    pub expanded: bool,
    pub skill_has_trailing_user: bool,
    pub message_key: Option<String>,
}

/// Read-only view of one transcript item handed to Ratatui plugins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptEntry {
    pub index: usize,
    pub kind: TranscriptEntryKind,
    pub meta: TranscriptEntryMeta,
}

/// Styled Ratatui lines plus interactive spots and line backgrounds produced by a renderer.
#[derive(Clone, Default)]
pub struct RenderedView {
    pub lines: Vec<Line<'static>>,
    pub spots: Vec<TuiSpot>,
    pub background_spans: Vec<(usize, usize, Color)>,
    /// Opaque host-owned media attachments (OSC 8 hyperlinks, Kitty images) preserved across wrappers.
    #[doc(hidden)]
    pub host_attachments: Option<Arc<dyn Any + Send + Sync>>,
}

impl std::fmt::Debug for RenderedView {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RenderedView")
            .field("lines_len", &self.lines.len())
            .field("spots_len", &self.spots.len())
            .field("background_spans_len", &self.background_spans.len())
            .finish()
    }
}

impl RenderedView {
    pub fn from_lines(lines: Vec<Line<'static>>) -> Self {
        Self {
            lines,
            spots: Vec::new(),
            background_spans: Vec::new(),
            host_attachments: None,
        }
    }
}

/// One laid-out block in the scrollable transcript.
#[derive(Clone)]
pub struct RenderedBlock {
    pub transcript_index: Option<usize>,
    pub extension_index: Option<usize>,
    pub group_key: Option<String>,
    pub lines: Arc<Vec<Line<'static>>>,
    pub spots: Arc<Vec<TuiSpot>>,
    pub background_spans: Arc<Vec<(usize, usize, Color)>>,
    pub is_prompt_boundary: bool,
    pub working: bool,
    /// Optional explicit blank-line gap inserted above this block (`None` uses host default gap).
    pub gap_before: Option<usize>,
    /// Opaque host-owned media attachments (OSC 8 hyperlinks, Kitty images) preserved across wrappers.
    #[doc(hidden)]
    pub host_attachments: Option<Arc<dyn Any + Send + Sync>>,
}

impl std::fmt::Debug for RenderedBlock {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RenderedBlock")
            .field("transcript_index", &self.transcript_index)
            .field("group_key", &self.group_key)
            .field("lines_len", &self.lines.len())
            .field("spots_len", &self.spots.len())
            .field("gap_before", &self.gap_before)
            .finish()
    }
}

impl RenderedBlock {
    pub fn from_view(transcript_index: Option<usize>, view: RenderedView) -> Self {
        Self {
            transcript_index,
            extension_index: None,
            group_key: None,
            lines: Arc::new(view.lines),
            spots: Arc::new(view.spots),
            background_spans: Arc::new(view.background_spans),
            is_prompt_boundary: false,
            working: false,
            gap_before: None,
            host_attachments: view.host_attachments,
        }
    }
}

/// Result of laying out the transcript through the [`TranscriptMiddleware`] chain.
#[derive(Debug, Clone, Default)]
pub struct TranscriptLayout {
    pub blocks: Vec<RenderedBlock>,
    /// Optional delay in milliseconds before the host should schedule a follow-up repaint
    /// (e.g. live running-row reveal delay, sliding thinking preview tick, or copied-chip flash).
    pub next_repaint_in_ms: Option<u64>,
}

/// Read-only layout environment passed to [`TranscriptMiddleware`], widget renderers, and regions.
pub struct TuiLayoutEnv<'a> {
    pub width: usize,
    pub pad: usize,
    pub tools_expanded: bool,
    pub hide_thinking: bool,
    pub is_running: bool,
    pub animation_frame: usize,
    pub now_ms: i64,
    pub hovered_spot: Option<TuiSpotKey>,
    pub activities: &'a dyn ActivityLookup,
    pub density: PresentationDensity,
    pub icon_set: PresentationIconSet,
    pub active_provider: &'a str,
    pub active_model: &'a str,
    pub expand_hint: &'a str,
    pub code_block_indent: &'a str,
    pub hyperlinks: bool,
    pub show_images: bool,
    pub cwd: &'a str,
    pub env: &'a Environment,
}

/// Coordinate transform applied to opaque host-owned media attachments
/// (OSC 8 hyperlinks, inline images) when a plugin trims, clips, indents,
/// or frames a host-rendered [`RenderedView`] or [`RenderedBlock`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AttachmentTransform {
    /// Number of leading rows dropped from the source view before placement.
    pub skip_rows: usize,
    /// Optional maximum number of body rows kept after `skip_rows` (e.g. truncation).
    pub max_rows: Option<usize>,
    /// Optional maximum body column width kept before `col_offset` (e.g. frame clipping).
    pub max_cols: Option<usize>,
    /// Row offset added to each kept attachment in the destination block.
    pub row_offset: usize,
    /// Column offset added to each kept attachment in the destination block.
    pub col_offset: usize,
}

/// Reusable rendering services exposed by the host TUI to Ratatui plugins.
///
/// Every method signature uses [`ratatui_core`] types exclusively for cross-ABI invariance.
pub trait TuiHost {
    fn theme(&self) -> &dyn TuiTheme;

    /// Renders a single transcript entry at `width` using the host's width-aware per-item cache
    /// (hitting O(1) cached renders for both full viewport width and narrowed rail widths).
    fn render_entry_default(&self, index: usize, width: usize) -> Option<RenderedBlock>;

    /// Renders a tool entry's body at `width` (optionally unframed for nested/expanded tool rows).
    fn render_tool_body(
        &self,
        index: usize,
        width: usize,
        expanded: bool,
        unframed: bool,
    ) -> Option<RenderedView>;

    /// Renders Markdown with the active host theme and (optionally) registered [`super::MarkdownMiddleware`].
    fn render_markdown(&self, source: &str, opts: MarkdownOpts<'_>) -> RenderedView;

    /// Renders a unified or side-by-side split diff using the host's diff engine.
    fn render_diff(&self, req: DiffRenderRequest<'_>) -> Option<Vec<Line<'static>>>;

    /// Syntax-highlights source code in `lang` using the host's theme palette.
    fn highlight_code(&self, lang: &str, source: &str) -> Vec<Line<'static>>;

    /// Renders a LaTeX math expression into Unicode preview lines (or styled raw lines when `render_math` is false).
    fn render_latex(&self, source: &str, render_math: bool, width: usize) -> Vec<Line<'static>>;

    /// Optional status badges contributed by other UI extensions in the host (e.g. JS extensions).
    fn extension_statuses(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Shifts, trims, and clips opaque host-owned media attachments (OSC 8 hyperlinks, inline
    /// images) to stay aligned after a plugin wraps or crops a host-rendered view.
    fn transform_attachments(
        &self,
        attachments: Option<Arc<dyn Any + Send + Sync>>,
        transform: AttachmentTransform,
    ) -> Option<Arc<dyn Any + Send + Sync>> {
        let _ = transform;
        attachments
    }

    /// Merges multiple opaque host-owned media attachment bundles (already transformed into
    /// shared block coordinates) into one bundle.
    fn merge_attachments(
        &self,
        attachments: Vec<Arc<dyn Any + Send + Sync>>,
    ) -> Option<Arc<dyn Any + Send + Sync>> {
        attachments.into_iter().next()
    }
}

/// Reason for a host-level TUI reset event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiResetReason {
    NewSession,
    Resume,
    Clear,
    ToolsExpandToggled(bool),
}

/// Full session and agent lifecycle events forwarded to [`TranscriptMiddleware::on_tui_event`].
pub enum TuiLifecycleEvent<'a> {
    /// Live streaming agent event (`MessageStart`, `MessageUpdate`, `MessageEnd`, `ToolExecutionStart`, etc.).
    Agent(&'a AgentEvent),
    /// Emitted when a session turn settles (including abort/error outcomes), paired with current entries.
    AgentSettled {
        aborted: bool,
        entries: &'a [TranscriptEntry],
    },
    /// Emitted when a new session entry is appended (including delayed background custom entries).
    EntryAppended {
        entry: &'a SessionEntryView,
        entries: &'a [TranscriptEntry],
    },
    /// Emitted when a session history is loaded or resumed.
    SessionLoaded {
        session_entries: &'a [SessionEntryView],
        entries: &'a [TranscriptEntry],
    },
    /// Emitted when the TUI resets view state or toggles global expansion.
    Reset(TuiResetReason),
}

/// Next-handler continuation for [`TranscriptMiddleware::layout`].
pub type NextTranscriptLayout<'a> =
    &'a dyn Fn(&[TranscriptEntry], &TuiLayoutEnv<'_>, &dyn TuiHost) -> TranscriptLayout;

/// Composable middleware over the entire scrollable transcript layout.
///
/// Stock Pi layout is the innermost `next` handler; plugins wrap, group, frame, fold,
/// reorder, or filter blocks arbitrarily while preserving O(1) scroll cache hits via
/// [`Self::state_revision`].
pub trait TranscriptMiddleware: Send + Sync {
    fn layout(
        &self,
        entries: &[TranscriptEntry],
        env: &TuiLayoutEnv<'_>,
        host: &dyn TuiHost,
        next: NextTranscriptLayout<'_>,
    ) -> TranscriptLayout;

    /// Monotonic revision counter bumped whenever plugin-owned UI state changes
    /// (toggled fold/group/turn, live settings preview edit, copied-chip flash).
    fn state_revision(&self) -> u64 {
        0
    }

    /// Optional extra cache stamp contributed to one transcript item's per-item cache key.
    fn item_dynamic_stamp(
        &self,
        _entries: &[TranscriptEntry],
        _index: usize,
        _env: &TuiLayoutEnv<'_>,
    ) -> Option<u64> {
        None
    }

    /// Handles a click or interaction on a [`TuiSpot`] owned by this plugin.
    fn on_spot_event(
        &self,
        _spot: &TuiSpot,
        _event: TuiSpotEvent,
        _entries: &[TranscriptEntry],
        _env: &TuiLayoutEnv<'_>,
    ) -> TuiEffect {
        TuiEffect::None
    }

    /// Receives live agent, settled-turn, appended-entry, session-load, and reset lifecycle events.
    fn on_tui_event(&self, _event: TuiLifecycleEvent<'_>, _now_ms: i64) {}

    /// Drains any queued host effects produced during [`Self::on_tui_event`] (e.g. persisting a
    /// `"pi-tidy:turn"` custom session entry after `AgentSettled`).
    fn drain_effects(&self) -> Vec<TuiEffect> {
        Vec::new()
    }
}

/// Next-handler continuation for [`ToolWidgetRenderer::render_tool`].
pub type NextToolWidget<'a> = &'a dyn Fn(
    &TranscriptEntry,
    usize,
    bool,
    bool,
    &TuiLayoutEnv<'_>,
    &dyn TuiHost,
) -> Option<RenderedView>;

/// Composable direct-Ratatui renderer for one tool transcript item.
pub trait ToolWidgetRenderer: Send + Sync {
    fn revision(&self) -> u64 {
        0
    }

    fn matches(&self, _tool_name: &str) -> bool {
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn render_tool(
        &self,
        entry: &TranscriptEntry,
        width: usize,
        expanded: bool,
        unframed: bool,
        env: &TuiLayoutEnv<'_>,
        host: &dyn TuiHost,
        next: NextToolWidget<'_>,
    ) -> Option<RenderedView>;
}

/// Next-handler continuation for [`MessageWidgetRenderer::render_message`].
pub type NextMessageWidget<'a> =
    &'a dyn Fn(&TranscriptEntry, usize, &TuiLayoutEnv<'_>, &dyn TuiHost) -> Option<RenderedView>;

/// Composable direct-Ratatui renderer for one non-tool transcript message item.
pub trait MessageWidgetRenderer: Send + Sync {
    fn revision(&self) -> u64 {
        0
    }

    fn render_message(
        &self,
        entry: &TranscriptEntry,
        width: usize,
        env: &TuiLayoutEnv<'_>,
        host: &dyn TuiHost,
        next: NextMessageWidget<'_>,
    ) -> Option<RenderedView>;
}
