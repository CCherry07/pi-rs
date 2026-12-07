//! TUI-specific interaction state layered atop [`crate::runtime_state::StarlineRuntimeState`].

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use pi_plugin::ActivityStatus;
use pi_plugin::ratatui::{TuiLifecycleEvent, TuiOverlayLauncher, TuiResetReason};

use crate::config::{StarlineConfig, StarlineSegment};
use crate::runtime_state::StarlineRuntimeState;

const POPOVER_TOGGLE_COOLDOWN: Duration = Duration::from_millis(180);

/// Hit-box recorded for one painted pill on the footer bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PillHitBox {
    pub(crate) segment: StarlineSegment,
    /// Inclusive local X offset within the footer `Rect`.
    pub(crate) local_x_start: u16,
    /// Exclusive local X offset within the footer `Rect`.
    pub(crate) local_x_end: u16,
    /// Absolute screen X start for popover anchoring.
    pub(crate) screen_x: u16,
    /// Absolute screen Y row for popover anchoring.
    pub(crate) screen_y: u16,
    pub(crate) clickable: bool,
}

/// Snapshot of one activity row captured during render for the subagents popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubagentRow {
    pub(crate) kind: String,
    pub(crate) label: String,
    pub(crate) status: ActivityStatus,
    pub(crate) elapsed_secs: Option<u64>,
}

/// Shared UI state owned by one generation of [`crate::StarlinePlugin`].
pub(crate) struct StarlineUiState {
    config: RwLock<StarlineConfig>,
    launcher: RwLock<Option<TuiOverlayLauncher>>,
    tui_active: AtomicBool,
    revision: AtomicU64,
    runtime: Arc<StarlineRuntimeState>,
    subagents: RwLock<Vec<SubagentRow>>,
    pill_hits: RwLock<Vec<PillHitBox>>,
    active_popover: RwLock<Option<(StarlineSegment, u64)>>,
    last_closed_popover: RwLock<Option<(StarlineSegment, Instant)>>,
    next_popover_id: AtomicU64,
}

impl StarlineUiState {
    pub(crate) fn new(config: StarlineConfig, runtime: Arc<StarlineRuntimeState>) -> Self {
        Self {
            config: RwLock::new(config),
            launcher: RwLock::new(None),
            tui_active: AtomicBool::new(false),
            revision: AtomicU64::new(1),
            runtime,
            subagents: RwLock::new(Vec::new()),
            pill_hits: RwLock::new(Vec::new()),
            active_popover: RwLock::new(None),
            last_closed_popover: RwLock::new(None),
            next_popover_id: AtomicU64::new(1),
        }
    }

    pub(crate) fn runtime(&self) -> &Arc<StarlineRuntimeState> {
        &self.runtime
    }

    pub(crate) fn mark_tui_active(&self) {
        self.tui_active.store(true, Ordering::Release);
    }

    #[allow(dead_code)]
    pub(crate) fn is_tui_active(&self) -> bool {
        self.tui_active.load(Ordering::Acquire)
    }

    pub(crate) fn set_launcher(&self, launcher: TuiOverlayLauncher) {
        *self
            .launcher
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(launcher);
    }

    pub(crate) fn launcher(&self) -> Option<TuiOverlayLauncher> {
        self.launcher
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn config(&self) -> StarlineConfig {
        self.config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set_config(&self, next: StarlineConfig) {
        *self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
        self.bump_revision();
    }

    pub(crate) fn with_config_mut(&self, f: impl FnOnce(&mut StarlineConfig)) {
        let mut guard = self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut guard);
        drop(guard);
        self.bump_revision();
    }

    pub(crate) fn bump_revision(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    pub(crate) fn revision(&self) -> u64 {
        self.revision
            .load(Ordering::Relaxed)
            .wrapping_add(self.runtime.revision())
    }

    pub(crate) fn update_subagents_snapshot(&self, rows: Vec<SubagentRow>) {
        *self
            .subagents
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = rows;
    }

    pub(crate) fn subagents_snapshot(&self) -> Vec<SubagentRow> {
        self.subagents
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set_pill_hits(&self, hits: Vec<PillHitBox>) {
        *self
            .pill_hits
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hits;
    }

    pub(crate) fn hit_at(&self, local_x: u16) -> Option<PillHitBox> {
        self.pill_hits
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .copied()
            .find(|hit| local_x >= hit.local_x_start && local_x < hit.local_x_end)
    }

    pub(crate) fn anchor_for_segment(&self, segment: StarlineSegment) -> (u16, u16) {
        let guard = self
            .pill_hits
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(hit) = guard.iter().find(|h| h.segment == segment) {
            return (hit.screen_x, hit.screen_y);
        }
        if let Some(first) = guard.first() {
            return (first.screen_x, first.screen_y);
        }
        (2, 20)
    }

    pub(crate) fn on_tui_event(&self, event: &TuiLifecycleEvent<'_>, _now_ms: i64) {
        if matches!(
            event,
            TuiLifecycleEvent::Reset(TuiResetReason::NewSession | TuiResetReason::Resume)
        ) {
            self.runtime.reset_turn_history();
            self.bump_revision();
        }
    }

    pub(crate) fn begin_popover(&self, segment: StarlineSegment) -> u64 {
        let id = self.next_popover_id.fetch_add(1, Ordering::Relaxed);
        *self
            .active_popover
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((segment, id));
        id
    }

    pub(crate) fn end_popover(&self, segment: StarlineSegment, id: u64) {
        let mut active = self
            .active_popover
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *active == Some((segment, id)) {
            *active = None;
            *self
                .last_closed_popover
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some((segment, Instant::now()));
        }
    }

    /// Returns `true` when `segment`'s popover was just dismissed by an outside click on the same pill.
    pub(crate) fn was_just_dismissed(&self, segment: StarlineSegment) -> bool {
        let mut guard = self
            .last_closed_popover
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((closed_seg, at)) = *guard
            && closed_seg == segment
            && at.elapsed() <= POPOVER_TOGGLE_COOLDOWN
        {
            *guard = None;
            return true;
        }
        false
    }
}
