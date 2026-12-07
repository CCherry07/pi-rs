//! Shared per-generation interactive TUI state for [`crate::TidyPlugin`].
//!
//! Owned completely inside `pi-plugin-tidy` (`Arc<TidyUiState>`), shared between
//! `TidyTranscriptMiddleware`, `TidyMarkdownMiddleware`, `TidyToolWidgetRenderer`,
//! `TidyMessageWidgetRenderer`, `TidyCopyFilter`, `TidySettingsOverlay`, and `/tidy`.

use std::collections::{HashMap, HashSet};
use std::sync::{
    OnceLock, RwLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use pi_plugin::ratatui::{TuiEffect, TuiOverlayLauncher};

use crate::config::TidyConfig;

use super::turns::TurnStore;

/// Duration of the transient `copied` flash label after clicking a copy chip.
pub(crate) const COPIED_FLASH_MS: u64 = 1_500;

/// Mutable interactive UI state guarded by an `RwLock` inside [`TidyUiState`].
#[derive(Debug, Default)]
pub(crate) struct TidyRuntimeState {
    pub(crate) turn_store: TurnStore,
    pub(crate) group_levels: HashMap<String, bool>,
    pub(crate) group_open_tools: HashSet<usize>,
    pub(crate) group_open_thoughts: HashSet<(usize, usize)>,
    pub(crate) thought_growth: HashMap<usize, (usize, Instant)>,
    pub(crate) folded_sections: HashMap<(usize, String), bool>,
    pub(crate) copied_chip: Option<(String, Instant)>,
    pub(crate) pending_effects: Vec<TuiEffect>,
    /// Snapshot of collapsible turns `(ordinal, turn_key, currently_folded)` from the latest layout pass
    /// so `/tidy turn [N|last]` can toggle a turn directly from [`crate::command::TidyCommand`].
    pub(crate) last_turns: Vec<(usize, String, bool)>,
    /// Monotonic index of the most recently started assistant entry observed via `AgentEvent`.
    pub(crate) active_assistant_index: Option<usize>,
}

/// Generation-local shared UI state for tidy rendering, commands, and live-preview settings.
pub(crate) struct TidyUiState {
    config: RwLock<TidyConfig>,
    revision: AtomicU64,
    config_revision: AtomicU64,
    tui_active: AtomicBool,
    launcher: OnceLock<TuiOverlayLauncher>,
    pub(crate) runtime: RwLock<TidyRuntimeState>,
}

impl TidyUiState {
    pub(crate) fn new(config: TidyConfig) -> Self {
        Self {
            config: RwLock::new(config),
            revision: AtomicU64::new(1),
            config_revision: AtomicU64::new(1),
            tui_active: AtomicBool::new(false),
            launcher: OnceLock::new(),
            runtime: RwLock::new(TidyRuntimeState::default()),
        }
    }

    pub(crate) fn config(&self) -> TidyConfig {
        self.config
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Lightweight lock-only check for per-item dynamic stamps without cloning [`TidyConfig`].
    pub(crate) fn stamp_flags(&self) -> (bool, bool) {
        self.config
            .read()
            .map(|guard| (guard.enabled, guard.user_message_time))
            .unwrap_or((false, false))
    }

    pub(crate) fn config_revision(&self) -> u64 {
        self.config_revision.load(Ordering::Acquire)
    }

    pub(crate) fn set_config(&self, config: TidyConfig) {
        if let Ok(mut guard) = self.config.write() {
            *guard = config;
        }
        self.config_revision.fetch_add(1, Ordering::AcqRel);
        self.bump_revision();
    }

    pub(crate) fn with_config_mut<R>(&self, f: impl FnOnce(&mut TidyConfig) -> R) -> Option<R> {
        let mut guard = self.config.write().ok()?;
        let out = f(&mut guard);
        drop(guard);
        self.config_revision.fetch_add(1, Ordering::AcqRel);
        self.bump_revision();
        Some(out)
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub(crate) fn bump_revision(&self) {
        self.revision.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn mark_tui_active(&self) {
        self.tui_active.store(true, Ordering::Release);
    }

    pub(crate) fn is_tui_active(&self) -> bool {
        self.tui_active.load(Ordering::Acquire)
    }

    pub(crate) fn set_launcher(&self, launcher: TuiOverlayLauncher) {
        let _ = self.launcher.set(launcher);
    }

    pub(crate) fn launcher(&self) -> Option<&TuiOverlayLauncher> {
        self.launcher.get()
    }

    pub(crate) fn group_is_open(&self, group_key: &str, default_open: bool) -> bool {
        self.runtime
            .read()
            .ok()
            .and_then(|rt| rt.group_levels.get(group_key).copied())
            .unwrap_or(default_open)
    }

    pub(crate) fn toggle_group(&self, group_key: &str) {
        let default_open = self.config().group_open;
        if let Ok(mut rt) = self.runtime.write() {
            let current = rt
                .group_levels
                .get(group_key)
                .copied()
                .unwrap_or(default_open);
            rt.group_levels.insert(group_key.to_string(), !current);
        }
        self.bump_revision();
    }

    pub(crate) fn group_tool_expanded(&self, transcript_index: usize) -> bool {
        self.runtime
            .read()
            .ok()
            .is_some_and(|rt| rt.group_open_tools.contains(&transcript_index))
    }

    pub(crate) fn toggle_group_tool(&self, group_key: &str, transcript_index: usize) {
        if let Ok(mut rt) = self.runtime.write() {
            rt.group_levels.insert(group_key.to_string(), true);
            if !rt.group_open_tools.remove(&transcript_index) {
                rt.group_open_tools.insert(transcript_index);
            }
        }
        self.bump_revision();
    }

    pub(crate) fn thought_expanded(&self, transcript_index: usize, segment_index: usize) -> bool {
        self.runtime.read().ok().is_some_and(|rt| {
            rt.group_open_thoughts
                .contains(&(transcript_index, segment_index))
        })
    }

    pub(crate) fn toggle_thought(
        &self,
        group_key: &str,
        transcript_index: usize,
        segment_index: usize,
    ) {
        if let Ok(mut rt) = self.runtime.write() {
            if !group_key.is_empty() {
                rt.group_levels.insert(group_key.to_string(), true);
            }
            let key = (transcript_index, segment_index);
            if !rt.group_open_thoughts.remove(&key) {
                rt.group_open_thoughts.insert(key);
            }
        }
        self.bump_revision();
    }

    pub(crate) fn section_is_open(&self, transcript_index: usize, section_id: &str) -> bool {
        self.runtime.read().ok().is_some_and(|rt| {
            rt.folded_sections
                .get(&(transcript_index, section_id.to_string()))
                .copied()
                .unwrap_or(false)
        })
    }

    pub(crate) fn toggle_folded_section(&self, transcript_index: usize, section_id: &str) {
        if let Ok(mut rt) = self.runtime.write() {
            let key = (transcript_index, section_id.to_string());
            let next = !rt.folded_sections.get(&key).copied().unwrap_or(false);
            rt.folded_sections.insert(key, next);
        }
        self.bump_revision();
    }

    pub(crate) fn set_copied_chip(&self, chip_id: String) {
        if let Ok(mut rt) = self.runtime.write() {
            rt.copied_chip = Some((
                chip_id,
                Instant::now() + Duration::from_millis(COPIED_FLASH_MS),
            ));
        }
        self.bump_revision();
    }

    /// Returns the currently flashing copied chip ID, plus remaining milliseconds until expiry.
    pub(crate) fn active_copied_chip(&self, now: Instant) -> Option<(String, u64)> {
        let rt = self.runtime.read().ok()?;
        let (id, until) = rt.copied_chip.as_ref()?;
        if now < *until {
            let rem = until.saturating_duration_since(now).as_millis() as u64;
            Some((id.clone(), rem.max(1)))
        } else {
            None
        }
    }

    pub(crate) fn toggle_turn_by_ordinal(&self, ordinal: Option<usize>) -> Result<String, String> {
        let mut rt = self
            .runtime
            .write()
            .map_err(|_| "tidy state lock poisoned".to_string())?;
        if rt.last_turns.is_empty() {
            return Err("No collapsible turns in the current transcript".to_string());
        }
        let target = match ordinal {
            None => rt.last_turns.last().cloned(),
            Some(n) => rt.last_turns.iter().find(|(ord, _, _)| *ord == n).cloned(),
        };
        let Some((ord, turn_key, currently_folded)) = target else {
            return Err(format!(
                "Turn {} not found ({} collapsible turn{} available)",
                ordinal.unwrap_or(0),
                rt.last_turns.len(),
                if rt.last_turns.len() == 1 { "" } else { "s" }
            ));
        };
        let now_open = rt.turn_store.toggle_turn(&turn_key, currently_folded);
        for entry in &mut rt.last_turns {
            if entry.1 == turn_key {
                entry.2 = !now_open;
            }
        }
        drop(rt);
        self.bump_revision();
        Ok(format!(
            "Turn {ord} {}",
            if now_open { "expanded" } else { "folded" }
        ))
    }

    pub(crate) fn reset_view_state(&self, clear_turns: bool) {
        if let Ok(mut rt) = self.runtime.write() {
            rt.group_levels.clear();
            rt.group_open_tools.clear();
            rt.group_open_thoughts.clear();
            rt.folded_sections.clear();
            rt.copied_chip = None;
            if clear_turns {
                rt.turn_store.clear();
                rt.thought_growth.clear();
                rt.last_turns.clear();
                rt.active_assistant_index = None;
            }
        }
        self.config_revision.fetch_add(1, Ordering::AcqRel);
        self.bump_revision();
    }

    pub(crate) fn set_tools_expanded(&self, expanded: bool) {
        if let Ok(mut rt) = self.runtime.write() {
            rt.group_levels.clear();
            rt.group_open_tools.clear();
            rt.group_open_thoughts.clear();
            rt.folded_sections.clear();
            if expanded {
                // Keep overrides cleared; global expand will show details on click or ungrouped items.
            }
        }
        self.config_revision.fetch_add(1, Ordering::AcqRel);
        self.bump_revision();
    }

    pub(crate) fn drain_effects(&self) -> Vec<TuiEffect> {
        let Ok(mut rt) = self.runtime.write() else {
            return Vec::new();
        };
        let mut out = std::mem::take(&mut rt.pending_effects);
        for saved in rt.turn_store.drain_pending_persist() {
            if let Ok(data) = serde_json::to_value(&saved) {
                out.push(TuiEffect::PersistCustomEntry {
                    custom_type: super::turns::TURN_ENTRY_TYPE.to_string(),
                    data,
                });
            }
        }
        out
    }
}
