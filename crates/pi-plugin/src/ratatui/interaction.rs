//! Terminal-agnostic interaction, hit-testing, copy filter, region widget, and overlay contracts.
//!
//! Never depends on `crossterm` or any OS terminal backend; `apps/pi-cli` translates raw
//! terminal events into these types.

use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect;
use tokio::sync::oneshot;

use crate::{NoticeLevel, PluginId};

pub use crate::{
    UiMouseButton as TuiMouseButton, UiMouseEvent as TuiMouseEvent,
    UiMouseEventKind as TuiMouseEventKind,
};

/// Terminal-agnostic modifier flags for [`TuiKeyEvent`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct TuiKeyModifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

impl TuiKeyModifiers {
    pub const NONE: Self = Self {
        shift: false,
        ctrl: false,
        alt: false,
    };
    pub const SHIFT: Self = Self {
        shift: true,
        ctrl: false,
        alt: false,
    };
    pub const CTRL: Self = Self {
        shift: false,
        ctrl: true,
        alt: false,
    };
    pub const ALT: Self = Self {
        shift: false,
        ctrl: false,
        alt: true,
    };

    pub const fn is_empty(self) -> bool {
        !self.shift && !self.ctrl && !self.alt
    }
}

/// Terminal-agnostic key codes delivered to [`TuiOverlay::handle_key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TuiKeyCode {
    Char(char),
    Enter,
    Esc,
    Backspace,
    Delete,
    Tab,
    BackTab,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
}

/// Terminal-agnostic keyboard input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TuiKeyEvent {
    pub code: TuiKeyCode,
    pub modifiers: TuiKeyModifiers,
}

impl TuiKeyEvent {
    pub const fn new(code: TuiKeyCode, modifiers: TuiKeyModifiers) -> Self {
        Self { code, modifiers }
    }

    pub const fn plain(code: TuiKeyCode) -> Self {
        Self::new(code, TuiKeyModifiers::NONE)
    }

    pub const fn ctrl(c: char) -> Self {
        Self::new(TuiKeyCode::Char(c), TuiKeyModifiers::CTRL)
    }
}

/// Cursor shape requested when hovering a [`TuiSpot`] (maps to OSC 22 in supporting terminals).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TuiCursor {
    #[default]
    Default,
    Pointer,
}

/// Hover background highlight mode when hovering a [`TuiSpot`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TuiHoverBand {
    #[default]
    None,
    /// Highlight only `col_start..col_end` on the hovered line.
    SpanRange,
    /// Highlight the full viewport width on the hovered line with `SelectedBg`.
    FullLine,
}

/// Stable identity of a [`TuiSpot`] for hover comparison across renders.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TuiSpotKey {
    pub owner: PluginId,
    pub action_id: String,
    pub payload: String,
}

/// Clickable / hoverable region recorded on a [`super::RenderedView`] or [`super::RenderedBlock`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiSpot {
    /// Block-local 0-based line index.
    pub line: usize,
    /// Inclusive display column (0-based from left of transcript viewport).
    pub col_start: usize,
    /// Exclusive display column.
    pub col_end: usize,
    /// Owning plugin identity used to route click events.
    pub owner: PluginId,
    /// Plugin-defined action identifier (e.g. `"copy_chip"`, `"turn_header"`).
    pub action_id: String,
    /// Opaque plugin-defined payload (e.g. turn key, group key, text to copy).
    pub payload: String,
    /// Pointer cursor shape on hover.
    pub cursor: TuiCursor,
    /// Optional hover highlight band.
    pub hover_band: TuiHoverBand,
}

impl TuiSpot {
    pub fn key(&self) -> TuiSpotKey {
        TuiSpotKey {
            owner: self.owner.clone(),
            action_id: self.action_id.clone(),
            payload: self.payload.clone(),
        }
    }
}

/// Pointer interaction delivered to [`super::TranscriptMiddleware::on_spot_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiSpotEvent {
    Click,
}

/// Host side effects returned by [`super::TranscriptMiddleware`], [`TuiRegionWidget`],
/// [`TuiOverlay`], or drained after [`super::TuiLifecycleEvent`] handling.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TuiEffect {
    #[default]
    None,
    /// Event was handled (redraw if middleware revision advanced).
    Handled,
    /// Copy text to the OS/OSC 52 clipboard and optionally display a transient notice.
    CopyToClipboard {
        text: String,
        notice: Option<String>,
    },
    /// Toggle expansion state of a single transcript item by index.
    ToggleItem { transcript_index: usize },
    /// Append a Pi v4 custom session entry (`custom_type`, JSON `data`).
    PersistCustomEntry {
        custom_type: String,
        data: serde_json::Value,
    },
    /// Trigger an in-place runtime generation reload (`/reload`).
    RequestReload,
    /// Show a transient status notice in the host UI.
    Notify { message: String, level: NoticeLevel },
    /// Open an `http://` or `https://` URL in the user's browser.
    OpenUrl(String),
    /// Submit a slash command (for example `"/starline settings"`) through the active session loop.
    RunCommand(String),
    /// Schedule a lightweight follow-up repaint after `delay_ms` milliseconds.
    RequestRepaintAfterMs(u64),
    /// Execute a sequence of effects in order.
    Batch(Vec<TuiEffect>),
}

impl TuiEffect {
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub fn batch(effects: Vec<Self>) -> Self {
        let mut flat = Vec::new();
        for effect in effects {
            match effect {
                Self::None => {}
                Self::Batch(inner) => flat.extend(inner),
                other => flat.push(other),
            }
        }
        match flat.len() {
            0 => Self::None,
            1 => flat.pop().unwrap_or(Self::None),
            _ => Self::Batch(flat),
        }
    }
}

/// Screen-space selection range passed to [`TuiCopyFilter::filter_copy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TuiCopyRange {
    pub start_row: usize,
    pub start_col: usize,
    pub end_row: usize,
    pub end_col: usize,
}

/// Post-processes copied terminal selection text (e.g. stripping box borders/rails).
pub trait TuiCopyFilter: Send + Sync {
    fn filter_copy(&self, text: &str, screen_rows: &[&str], range: TuiCopyRange) -> Option<String>;
}

/// Host layout region where a [`TuiRegionWidget`] renders directly into Ratatui's [`Buffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TuiRegionPlacement {
    Header,
    AboveEditor,
    BelowEditor,
    Footer,
}

/// Persistent widget mounted into a host layout region and rendered directly into `&mut Buffer`.
pub trait TuiRegionWidget: Send + Sync {
    fn id(&self) -> &str;
    fn placement(&self) -> TuiRegionPlacement;
    /// Higher priority regions appear closer to the transcript/editor boundary.
    fn priority(&self) -> i32 {
        0
    }
    fn desired_height(
        &self,
        width: u16,
        env: &super::TuiLayoutEnv<'_>,
        host: &dyn super::TuiHost,
    ) -> u16;
    fn render(
        &self,
        area: Rect,
        buf: &mut Buffer,
        env: &super::TuiLayoutEnv<'_>,
        host: &dyn super::TuiHost,
    );
    /// Pointer cursor shape when hovering `(col, row)` inside `area` (screen coordinates).
    fn hover_cursor(
        &self,
        _col: u16,
        _row: u16,
        _area: Rect,
        _env: &super::TuiLayoutEnv<'_>,
        _host: &dyn super::TuiHost,
    ) -> TuiCursor {
        TuiCursor::Default
    }
    /// Handles a mouse event targeting this region's painted `area`.
    fn handle_mouse(
        &self,
        _mouse: TuiMouseEvent,
        _area: Rect,
        _env: &super::TuiLayoutEnv<'_>,
        _host: &dyn super::TuiHost,
    ) -> TuiEffect {
        TuiEffect::None
    }
    /// Observes session/agent lifecycle events without registering a [`super::TranscriptMiddleware`].
    fn on_tui_event(&self, _event: super::TuiLifecycleEvent<'_>, _now_ms: i64) {}
}

/// Contributes an optional short right-aligned hint to the native composer's top border.
pub trait TuiEditorHint: Send + Sync {
    fn id(&self) -> &str;
    fn hint(&self, env: &super::TuiLayoutEnv<'_>, host: &dyn super::TuiHost) -> Option<String>;
}

/// Host placement strategy for a [`TuiOverlay`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TuiOverlayPlacement {
    /// Replaces the composer area in the bottom pane (default).
    #[default]
    BottomPane,
    /// Floating popover anchored above `(anchor_x, anchor_y)` in screen coordinates.
    Popover {
        anchor_x: u16,
        anchor_y: u16,
        max_width: u16,
        max_height: u16,
        dismiss_on_outside_click: bool,
    },
}

/// Outcome of handling one key or mouse event inside a [`TuiOverlay`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiOverlayUpdate<O> {
    Ignored,
    Handled,
    Complete(O),
    Cancel,
    Effect(TuiEffect),
}

/// Interactive bottom-pane / modal Ratatui overlay launched asynchronously via [`super::TuiOverlayLauncher`].
pub trait TuiOverlay: Send + 'static {
    type Output: Send + 'static;

    fn title(&self) -> &str;
    fn placement(&self) -> TuiOverlayPlacement {
        TuiOverlayPlacement::BottomPane
    }
    fn desired_height(&self, width: u16, max_height: u16) -> u16;
    fn render(&self, area: Rect, buf: &mut Buffer, host: &dyn super::TuiHost);
    fn handle_key(&mut self, key: TuiKeyEvent) -> TuiOverlayUpdate<Self::Output>;
    fn handle_mouse(
        &mut self,
        _mouse: TuiMouseEvent,
        _area: Rect,
    ) -> TuiOverlayUpdate<Self::Output> {
        TuiOverlayUpdate::Ignored
    }
    /// Invoked if the host cancels or drops the overlay before `Complete`.
    fn on_cancel(&mut self) {}
}

/// Object-safe update outcome for [`ErasedTuiOverlay`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErasedOverlayUpdate {
    Ignored,
    Handled,
    Closed { effect: TuiEffect },
    Effect(TuiEffect),
}

/// Type-erased [`TuiOverlay`] held by the host's generic overlay slot.
pub trait ErasedTuiOverlay: Send {
    fn title(&self) -> &str;
    fn placement(&self) -> TuiOverlayPlacement;
    fn desired_height(&self, width: u16, max_height: u16) -> u16;
    fn render(&self, area: Rect, buf: &mut Buffer, host: &dyn super::TuiHost);
    fn handle_key(&mut self, key: TuiKeyEvent) -> ErasedOverlayUpdate;
    fn handle_mouse(&mut self, mouse: TuiMouseEvent, area: Rect) -> ErasedOverlayUpdate;
    fn cancel(&mut self);
}

struct TypedOverlayAdapter<O: TuiOverlay> {
    overlay: O,
    tx: Option<oneshot::Sender<Option<O::Output>>>,
    settled: bool,
}

impl<O: TuiOverlay> TypedOverlayAdapter<O> {
    fn map_update(&mut self, update: TuiOverlayUpdate<O::Output>) -> ErasedOverlayUpdate {
        match update {
            TuiOverlayUpdate::Ignored => ErasedOverlayUpdate::Ignored,
            TuiOverlayUpdate::Handled => ErasedOverlayUpdate::Handled,
            TuiOverlayUpdate::Effect(effect) => ErasedOverlayUpdate::Effect(effect),
            TuiOverlayUpdate::Complete(output) => {
                self.settled = true;
                if let Some(tx) = self.tx.take() {
                    let _ = tx.send(Some(output));
                }
                ErasedOverlayUpdate::Closed {
                    effect: TuiEffect::None,
                }
            }
            TuiOverlayUpdate::Cancel => {
                self.cancel();
                ErasedOverlayUpdate::Closed {
                    effect: TuiEffect::None,
                }
            }
        }
    }
}

impl<O: TuiOverlay> ErasedTuiOverlay for TypedOverlayAdapter<O> {
    fn title(&self) -> &str {
        self.overlay.title()
    }

    fn placement(&self) -> TuiOverlayPlacement {
        self.overlay.placement()
    }

    fn desired_height(&self, width: u16, max_height: u16) -> u16 {
        self.overlay.desired_height(width, max_height)
    }

    fn render(&self, area: Rect, buf: &mut Buffer, host: &dyn super::TuiHost) {
        self.overlay.render(area, buf, host);
    }

    fn handle_key(&mut self, key: TuiKeyEvent) -> ErasedOverlayUpdate {
        let update = self.overlay.handle_key(key);
        self.map_update(update)
    }

    fn handle_mouse(&mut self, mouse: TuiMouseEvent, area: Rect) -> ErasedOverlayUpdate {
        let update = self.overlay.handle_mouse(mouse, area);
        self.map_update(update)
    }

    fn cancel(&mut self) {
        if !self.settled {
            self.settled = true;
            self.overlay.on_cancel();
            if let Some(tx) = self.tx.take() {
                let _ = tx.send(None);
            }
        }
    }
}

impl<O: TuiOverlay> Drop for TypedOverlayAdapter<O> {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Wraps a typed [`TuiOverlay`] into an object-safe [`ErasedTuiOverlay`] and its result receiver.
pub fn erase_tui_overlay<O: TuiOverlay>(
    overlay: O,
) -> (
    Box<dyn ErasedTuiOverlay>,
    oneshot::Receiver<Option<O::Output>>,
) {
    let (tx, rx) = oneshot::channel();
    (
        Box::new(TypedOverlayAdapter {
            overlay,
            tx: Some(tx),
            settled: false,
        }),
        rx,
    )
}
