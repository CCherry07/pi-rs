//! Whole-turn folding, `"pi-tidy:turn"` session persistence, LLM/tool timing & metrics,
//! final reply framing, anchored sub-agent delegate notices, and [`TidyTranscriptMiddleware`]
//! matching `Andy8647/pi-tidy` (`turns/turn-state.ts`, `turns/turn-view.ts`, `turns/delegate-notices.ts`).

use std::any::Any;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Instant;

use pi_core::{AgentEvent, Message, StopReason, StreamEvent};
use pi_plugin::ratatui::style::{Modifier, Style};
use pi_plugin::ratatui::text::{Line, Span};
use pi_plugin::ratatui::{
    AttachmentTransform, MarkdownOpts, NextTranscriptLayout, RenderedBlock, RenderedView,
    ThemeBgToken, ThemeToken, TranscriptAssistantSegment, TranscriptEntry, TranscriptEntryKind,
    TranscriptLayout, TranscriptMiddleware, TranscriptToolState, TuiEffect, TuiHost, TuiHoverBand,
    TuiLayoutEnv, TuiLifecycleEvent, TuiResetReason, TuiSpot, TuiSpotEvent,
};
use pi_plugin::{PresentationIconSet, SessionEntryKind, SessionEntryView};
use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthStr;

use crate::colors::{format_message_time, format_tps, format_ttft};
use crate::config::{TidyCollapseTurns, TidyConfig, TidyStyle};
use crate::extension_notice::{
    DELEGATE_NOTICE_TYPE, NoticeTone, notice_body_text, notice_label, notice_text,
};
use crate::icons::{COPIED_CHIP, COPY_CHIP, DELEGATE_AGENT_ICON, provider_icon, tool_kind_icon};
use crate::nested_calls::{nested_call_ids, nested_run_of};

use super::chrome::{
    ACTION_COPY_CHIP, ACTION_GROUP_HEADER, ACTION_GROUP_THOUGHT_ROW, ACTION_GROUP_TOOL_ROW,
    ACTION_NESTED_FOLD_ROW, ACTION_NOTICE_ROW, ACTION_QUOTE_CHIP, ACTION_SKILL_TOGGLE,
    ACTION_TURN_HEADER, FRAME_PADDING_Y, GAP_PART, GAP_RUN, TidyFrameOptions, clip_spans_to_width,
    close_bottom_rail_corner, decode_copy_chip_payload, hover_band_line, hovered_copy_chip_id,
    is_spot_hovered, join_box_corners, make_copy_chip_spot, make_spot, message_header_spans,
    render_tidy_frame_lines, spans_width, trim_blank_line_edges_with_offset, wrap_plain_lines,
};
use super::groups::{
    GroupEntry, THOUGHT_TICK_MS, collect_tool_group, is_hidden_job_notification, is_pinned_tool,
    next_group_is_open, render_standalone_thinking_segment, render_tool_group_block,
    tool_color_style, tool_kind_name,
};
use super::state::TidyUiState;
use super::tools::{
    render_tidy_error_card, render_tidy_shell_card, render_tidy_skill_invocation,
    render_tidy_summary_card, render_tidy_user_message,
};

/// Wire-compatible custom session entry type matching TS `pi-tidy:turn`.
pub(crate) const TURN_ENTRY_TYPE: &str = "pi-tidy:turn";

/// Completion outcome for one agent turn (wire-compatible with TS `TurnOutcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TurnOutcome {
    Running,
    Completed,
    Interrupted,
    Error,
    Incomplete,
    Unknown,
}

impl TurnOutcome {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Interrupted => "interrupted",
            Self::Error => "error",
            Self::Incomplete => "incomplete",
            Self::Unknown => "unknown",
        }
    }
}

/// Wire-compatible custom entry payload written to session JSONL under `"pi-tidy:turn"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SavedTurn {
    pub(crate) keys: Vec<String>,
    pub(crate) started_at: i64,
    pub(crate) ended_at: i64,
    pub(crate) outcome: TurnOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tool_ms: Option<i64>,
}

/// Live per-step LLM timing and throughput sample (not persisted; live session display only).
#[derive(Debug, Clone, Default)]
pub(crate) struct TurnLlmStepMetrics {
    pub(crate) ttft_ms: Option<f64>,
    pub(crate) duration_ms: Option<f64>,
    pub(crate) output_tokens: Option<u64>,
    pub(crate) stop_reason: Option<String>,
}

/// Aggregated whole-turn metrics for `tidy.replyMetrics`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TurnLlmMetrics {
    pub(crate) ttft_ms: Option<f64>,
    pub(crate) tps: Option<f64>,
}

/// Computes the union duration (ms) of possibly overlapping `[start, end]` intervals (TS `unionMs`).
pub(crate) fn union_ms(intervals: &[(i64, i64)]) -> i64 {
    if intervals.is_empty() {
        return 0;
    }
    let mut sorted = intervals.to_vec();
    sorted.sort_by_key(|&(start, _)| start);
    let mut end = i64::MIN;
    let mut total = 0i64;
    for (start, stop) in sorted {
        let clamped_start = start.max(end);
        if stop > clamped_start {
            total = total.saturating_add(stop - clamped_start);
        }
        if stop > end {
            end = stop;
        }
    }
    total
}

/// Session-scoped turn tracking store mounted inside [`TidyUiState`].
#[derive(Debug, Default)]
pub(crate) struct TurnStore {
    pub(crate) saved_turns: Vec<SavedTurn>,
    pub(crate) pending_persist: Vec<SavedTurn>,
    pub(crate) active_started_at_ms: Option<i64>,
    pub(crate) active_tool_starts: HashMap<String, i64>,
    pub(crate) active_tool_intervals: Vec<(i64, i64)>,
    pub(crate) pending_request_at_ms: Option<i64>,
    pub(crate) pending_first_token_at_ms: Option<i64>,
    pub(crate) pending_step_key: Option<String>,
    /// Keyed by `item_message_key` (`assistant:{ts}:{provider}:{model}`).
    pub(crate) step_metrics: HashMap<String, TurnLlmStepMetrics>,
    pub(crate) open_overrides: HashMap<String, bool>,
    pub(crate) open_notices: HashSet<String>,
}

impl TurnStore {
    pub(crate) fn clear(&mut self) {
        self.saved_turns.clear();
        self.pending_persist.clear();
        self.active_started_at_ms = None;
        self.active_tool_starts.clear();
        self.active_tool_intervals.clear();
        self.pending_request_at_ms = None;
        self.pending_first_token_at_ms = None;
        self.pending_step_key = None;
        self.step_metrics.clear();
        self.open_overrides.clear();
        self.open_notices.clear();
    }

    pub(crate) fn begin(&mut self, now_ms: i64) {
        if self.active_started_at_ms.is_some() {
            return;
        }
        self.active_started_at_ms = Some(now_ms);
        self.active_tool_starts.clear();
        self.active_tool_intervals.clear();
        self.pending_request_at_ms = None;
        self.pending_first_token_at_ms = None;
        self.pending_step_key = None;
    }

    pub(crate) fn note_assistant_start(&mut self, step_key: String, now_ms: i64) {
        self.begin(now_ms);
        if self.active_tool_starts.is_empty() {
            self.pending_request_at_ms = Some(now_ms);
            self.pending_first_token_at_ms = None;
            self.pending_step_key = Some(step_key);
        }
    }

    pub(crate) fn note_first_token(&mut self, now_ms: i64) {
        if self.active_started_at_ms.is_none() || !self.active_tool_starts.is_empty() {
            return;
        }
        if self.pending_step_key.is_some() && self.pending_first_token_at_ms.is_none() {
            self.pending_first_token_at_ms = Some(now_ms);
        }
    }

    pub(crate) fn note_assistant_end(
        &mut self,
        step_key: String,
        duration_ms: Option<f64>,
        output_tokens: Option<u64>,
        stop_reason: Option<String>,
    ) {
        let ttft_ms = if self.pending_step_key.as_deref() == Some(step_key.as_str())
            || self.pending_step_key.is_some()
        {
            self.pending_first_token_at_ms
                .zip(self.pending_request_at_ms)
                .map(|(first, req)| (first - req).max(0) as f64)
        } else {
            None
        };
        if ttft_ms.is_some() || duration_ms.is_some() || output_tokens.is_some() {
            self.step_metrics.insert(
                step_key,
                TurnLlmStepMetrics {
                    ttft_ms,
                    duration_ms: duration_ms.filter(|v| v.is_finite() && *v > 0.0),
                    output_tokens: output_tokens.filter(|&v| v > 0),
                    stop_reason,
                },
            );
        }
        self.pending_request_at_ms = None;
        self.pending_first_token_at_ms = None;
        self.pending_step_key = None;
    }

    pub(crate) fn tool_start(&mut self, id: &str, now_ms: i64) {
        self.begin(now_ms);
        self.active_tool_starts.insert(id.to_string(), now_ms);
    }

    pub(crate) fn tool_end(&mut self, id: &str, now_ms: i64) {
        if let Some(start) = self.active_tool_starts.remove(id) {
            self.active_tool_intervals.push((start, now_ms));
        }
    }

    pub(crate) fn settle(
        &mut self,
        entries: &[TranscriptEntry],
        aborted: bool,
        now_ms: i64,
    ) -> Option<SavedTurn> {
        let started_at = self.active_started_at_ms.take()?;
        let mut intervals = std::mem::take(&mut self.active_tool_intervals);
        for (_, start) in self.active_tool_starts.drain() {
            intervals.push((start, now_ms));
        }
        let tool_ms = union_ms(&intervals);
        self.pending_request_at_ms = None;
        self.pending_first_token_at_ms = None;
        self.pending_step_key = None;

        let segment_start = find_trailing_turn_start(entries);
        let mut keys = Vec::new();
        let mut last_stop_reason: Option<&str> = None;
        let mut has_assistant = false;
        let mut earliest_ts = started_at;
        for entry in entries.iter().skip(segment_start) {
            if let Some(key) = item_message_key(entry) {
                if matches!(
                    entry.kind,
                    TranscriptEntryKind::User { .. } | TranscriptEntryKind::SkillInvocation { .. }
                ) && let Some(ts) = entry.meta.timestamp_ms
                {
                    earliest_ts = earliest_ts.min(ts);
                }
                keys.push(key);
            }
            if matches!(entry.kind, TranscriptEntryKind::Assistant { .. }) {
                has_assistant = true;
                if let Some(reason) = entry.meta.stop_reason.as_deref() {
                    last_stop_reason = Some(reason);
                }
            }
        }
        if !has_assistant && keys.is_empty() {
            return None;
        }
        let outcome = if aborted || last_stop_reason == Some("aborted") {
            TurnOutcome::Interrupted
        } else if last_stop_reason == Some("error") {
            TurnOutcome::Error
        } else if last_stop_reason == Some("length") {
            TurnOutcome::Incomplete
        } else {
            TurnOutcome::Completed
        };
        let saved = SavedTurn {
            keys,
            started_at: earliest_ts,
            ended_at: now_ms.max(earliest_ts),
            outcome,
            tool_ms: Some(tool_ms),
        };
        self.saved_turns.push(saved.clone());
        self.pending_persist.push(saved.clone());
        Some(saved)
    }

    pub(crate) fn restore_session_entry(&mut self, entry: &SessionEntryView) {
        if *entry.kind() != SessionEntryKind::Custom {
            return;
        }
        let Ok(raw) = serde_json::from_str::<serde_json::Value>(entry.raw().get()) else {
            return;
        };
        let custom_type = raw
            .get("customType")
            .or_else(|| raw.get("custom_type"))
            .and_then(serde_json::Value::as_str);
        if custom_type != Some(TURN_ENTRY_TYPE) {
            return;
        }
        let Some(data) = raw.get("data") else {
            return;
        };
        if let Ok(saved) = serde_json::from_value::<SavedTurn>(data.clone())
            && saved.ended_at >= saved.started_at
        {
            self.saved_turns.push(saved);
        }
    }

    pub(crate) fn toggle_turn(&mut self, turn_key: &str, currently_folded: bool) -> bool {
        let next_open = currently_folded;
        self.open_overrides.insert(turn_key.to_string(), next_open);
        next_open
    }

    pub(crate) fn toggle_notice(&mut self, notice_key: &str) -> bool {
        if self.open_notices.remove(notice_key) {
            false
        } else {
            self.open_notices.insert(notice_key.to_string());
            true
        }
    }

    pub(crate) fn drain_pending_persist(&mut self) -> Vec<SavedTurn> {
        std::mem::take(&mut self.pending_persist)
    }
}

fn find_trailing_turn_start(entries: &[TranscriptEntry]) -> usize {
    for idx in (0..entries.len()).rev() {
        let is_paired_user = idx > 0
            && matches!(entries[idx].kind, TranscriptEntryKind::User { .. })
            && matches!(
                entries[idx - 1].kind,
                TranscriptEntryKind::SkillInvocation { .. }
            )
            && entries[idx - 1].meta.skill_has_trailing_user;
        if !is_paired_user
            && matches!(
                entries[idx].kind,
                TranscriptEntryKind::User { .. } | TranscriptEntryKind::SkillInvocation { .. }
            )
        {
            return idx;
        }
    }
    0
}

/// Wire-compatible message key matching TS `turn-state.ts::messageKey`.
pub(crate) fn item_message_key(entry: &TranscriptEntry) -> Option<String> {
    if let Some(ref k) = entry.meta.message_key {
        return Some(k.clone());
    }
    match &entry.kind {
        TranscriptEntryKind::Tool { id, .. } => Some(format!("tool:{}", id.as_str())),
        TranscriptEntryKind::User { .. } | TranscriptEntryKind::SkillInvocation { .. } => {
            let ts = entry.meta.timestamp_ms?;
            Some(format!("user:{ts}::"))
        }
        TranscriptEntryKind::Assistant { .. } => {
            let ts = entry.meta.timestamp_ms?;
            let provider = entry.meta.provider.as_deref().unwrap_or("");
            let model = entry.meta.model.as_deref().unwrap_or("");
            Some(format!("assistant:{ts}:{provider}:{model}"))
        }
        _ => None,
    }
}

/// One run reported inside a `billion-context:delegate-notification` custom message.
#[derive(Debug, Clone)]
pub(crate) struct DelegateRun {
    pub(crate) run_id: String,
    pub(crate) status: String,
    pub(crate) origin: Option<String>,
}

/// Parsed delegate notification record anchored to its launching tool call.
#[derive(Debug, Clone)]
pub(crate) struct AnchoredDelegateNotice {
    pub(crate) key: String,
    pub(crate) transcript_index: usize,
    pub(crate) timestamp_ms: i64,
    pub(crate) entry: serde_json::Value,
    pub(crate) fallback: String,
    pub(crate) runs: Vec<DelegateRun>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DelegateCounts {
    pub(crate) completed: usize,
    pub(crate) failed: usize,
    pub(crate) other: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct DerivedTurn {
    pub(crate) key: String,
    pub(crate) ordinal: usize,
    pub(crate) root_index: Option<usize>,
    pub(crate) item_indices: Vec<usize>,
    pub(crate) first_assistant_index: Option<usize>,
    pub(crate) last_assistant_index: Option<usize>,
    pub(crate) latest_text_index: Option<usize>,
    pub(crate) final_reply_index: Option<usize>,
    pub(crate) tool_indices: Vec<usize>,
    pub(crate) tool_ids: Vec<String>,
    pub(crate) started_at_ms: Option<i64>,
    pub(crate) ended_at_ms: Option<i64>,
    pub(crate) outcome: TurnOutcome,
    pub(crate) tool_ms: Option<i64>,
    pub(crate) llm_ms: Option<i64>,
    pub(crate) llm_metrics: TurnLlmMetrics,
    pub(crate) has_process: bool,
    pub(crate) delegates: DelegateCounts,
}

#[derive(Debug, Default)]
pub(crate) struct DerivedTurns {
    pub(crate) turns: Vec<DerivedTurn>,
    pub(crate) turn_by_item: HashMap<usize, usize>,
    pub(crate) anchored_by_tool: HashMap<String, Vec<AnchoredDelegateNotice>>,
    pub(crate) claimed_notice_indices: HashSet<usize>,
    pub(crate) parent_of: HashMap<String, String>,
}

fn assistant_has_text(entry: &TranscriptEntry) -> bool {
    let TranscriptEntryKind::Assistant { text, segments, .. } = &entry.kind else {
        return false;
    };
    !text.trim().is_empty()
        || segments
            .iter()
            .any(|seg| matches!(seg, TranscriptAssistantSegment::Text(t) if !t.trim().is_empty()))
}

fn assistant_has_thinking(entry: &TranscriptEntry) -> bool {
    let TranscriptEntryKind::Assistant {
        thinking, segments, ..
    } = &entry.kind
    else {
        return false;
    };
    !thinking.trim().is_empty()
        || segments.iter().any(
            |seg| matches!(seg, TranscriptAssistantSegment::Thinking(t) if !t.trim().is_empty()),
        )
}

fn parse_delegate_notice(
    index: usize,
    entry: &serde_json::Value,
    fallback: &str,
    meta_ts: Option<i64>,
) -> Option<AnchoredDelegateNotice> {
    if entry.get("customType").and_then(serde_json::Value::as_str) != Some(DELEGATE_NOTICE_TYPE) {
        return None;
    }
    let details = entry.get("details")?.as_object()?;
    if details.get("version").and_then(serde_json::Value::as_u64) != Some(1) {
        return None;
    }
    let raw_runs = details.get("runs")?.as_array()?;
    let mut runs = Vec::with_capacity(raw_runs.len());
    for raw in raw_runs {
        let obj = raw.as_object()?;
        let run_id = obj
            .get("runId")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())?
            .to_string();
        let status = obj
            .get("status")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())?
            .to_string();
        let origin = obj
            .get("originToolCallId")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        runs.push(DelegateRun {
            run_id,
            status,
            origin,
        });
    }
    if runs.is_empty() {
        return None;
    }
    let timestamp_ms = meta_ts
        .or_else(|| entry.get("timestamp").and_then(serde_json::Value::as_i64))
        .unwrap_or(0);
    let ids = runs
        .iter()
        .map(|r| r.run_id.as_str())
        .collect::<Vec<_>>()
        .join(",");
    Some(AnchoredDelegateNotice {
        key: format!("{timestamp_ms}:{ids}"),
        transcript_index: index,
        timestamp_ms,
        entry: entry.clone(),
        fallback: fallback.to_string(),
        runs,
    })
}

pub(crate) fn derive_turns(
    turn_store: &TurnStore,
    cfg: &TidyConfig,
    entries: &[TranscriptEntry],
    env: &TuiLayoutEnv<'_>,
) -> DerivedTurns {
    let mut result = DerivedTurns::default();
    if entries.is_empty() {
        return result;
    }

    for entry in entries {
        if let TranscriptEntryKind::Tool {
            id, render_result, ..
        } = &entry.kind
        {
            for nested_id in nested_call_ids(render_result.as_ref()) {
                result.parent_of.insert(nested_id, id.as_str().to_string());
            }
        }
    }

    struct RawTurn {
        root_index: Option<usize>,
        item_indices: Vec<usize>,
        has_assistant: bool,
    }
    let mut raw_turns: Vec<RawTurn> = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        let is_paired_user = idx > 0
            && matches!(entry.kind, TranscriptEntryKind::User { .. })
            && matches!(
                entries[idx - 1].kind,
                TranscriptEntryKind::SkillInvocation { .. }
            )
            && entries[idx - 1].meta.skill_has_trailing_user;
        if is_paired_user {
            continue;
        }
        if matches!(
            entry.kind,
            TranscriptEntryKind::User { .. } | TranscriptEntryKind::SkillInvocation { .. }
        ) {
            let should_open_new = raw_turns
                .last()
                .is_none_or(|t| t.has_assistant || t.root_index.is_some());
            if should_open_new {
                raw_turns.push(RawTurn {
                    root_index: Some(idx),
                    item_indices: Vec::new(),
                    has_assistant: false,
                });
            } else if let Some(last) = raw_turns.last_mut() {
                last.root_index = Some(idx);
            }
            continue;
        }
        if matches!(
            entry.kind,
            TranscriptEntryKind::Shell { .. }
                | TranscriptEntryKind::CompactionSummary { .. }
                | TranscriptEntryKind::BranchSummary { .. }
        ) {
            continue;
        }
        if raw_turns.is_empty() {
            raw_turns.push(RawTurn {
                root_index: None,
                item_indices: Vec::new(),
                has_assistant: false,
            });
        }
        let turn = raw_turns.last_mut().unwrap();
        if matches!(entry.kind, TranscriptEntryKind::Assistant { .. }) {
            turn.has_assistant = true;
        }
        turn.item_indices.push(idx);
    }

    let now_ms = env.now_ms;
    let total_raw = raw_turns.len();
    let mut tool_to_turn: HashMap<String, usize> = HashMap::new();
    let mut ordinal_counter = 0usize;

    for (raw_idx, raw) in raw_turns.into_iter().enumerate() {
        if raw.item_indices.is_empty() {
            continue;
        }
        let mut first_assistant_index = None;
        let mut last_assistant_index = None;
        let mut latest_text_index = None;
        let mut tool_indices = Vec::new();
        let mut tool_ids = Vec::new();
        let mut text_assistant_count = 0usize;
        let mut any_thinking = false;
        let mut any_error_stop = false;
        let mut msg_keys: HashSet<String> = HashSet::new();
        let mut llm_intervals: Vec<(i64, i64)> = Vec::new();
        let mut tool_dur_fallback_ms = 0.0_f64;
        let mut has_tool_dur_fallback = false;
        let mut has_streaming = false;

        if let Some(root_idx) = raw.root_index
            && let Some(k) = item_message_key(&entries[root_idx])
        {
            msg_keys.insert(k);
        }

        for &idx in &raw.item_indices {
            let entry = &entries[idx];
            if let Some(k) = item_message_key(entry) {
                msg_keys.insert(k);
            }
            match &entry.kind {
                TranscriptEntryKind::Assistant {
                    streaming, error, ..
                } => {
                    if first_assistant_index.is_none() {
                        first_assistant_index = Some(idx);
                    }
                    last_assistant_index = Some(idx);
                    if *streaming {
                        has_streaming = true;
                    }
                    if assistant_has_text(entry) {
                        latest_text_index = Some(idx);
                        text_assistant_count += 1;
                    }
                    if assistant_has_thinking(entry) {
                        any_thinking = true;
                    }
                    if error.is_some()
                        || matches!(
                            entry.meta.stop_reason.as_deref(),
                            Some("error" | "aborted" | "length")
                        )
                    {
                        any_error_stop = true;
                    }
                    if let Some(ts) = entry.meta.timestamp_ms
                        && let Some(dur) = entry.meta.duration_ms
                    {
                        llm_intervals.push((ts, ts.saturating_add(dur as i64)));
                    }
                }
                TranscriptEntryKind::Tool {
                    id,
                    render_result,
                    state,
                    ..
                } => {
                    tool_indices.push(idx);
                    tool_ids.push(id.as_str().to_string());
                    if matches!(
                        state,
                        TranscriptToolState::Pending | TranscriptToolState::Running
                    ) {
                        has_streaming = true;
                    }
                    if let Some(ms) = render_result
                        .as_ref()
                        .and_then(|r| r.get("durationMs"))
                        .and_then(serde_json::Value::as_f64)
                        .filter(|v| v.is_finite() && *v >= 0.0)
                    {
                        tool_dur_fallback_ms += ms;
                        has_tool_dur_fallback = true;
                    }
                }
                _ => {}
            }
        }

        let is_last_turn = raw_idx + 1 == total_raw;
        let is_live_turn = is_last_turn
            && (env.is_running || has_streaming || turn_store.active_started_at_ms.is_some());

        let matched_saved = if !is_live_turn {
            turn_store
                .saved_turns
                .iter()
                .rev()
                .find(|saved| saved.keys.iter().any(|k| msg_keys.contains(k)))
        } else {
            None
        };

        let final_reply_index = last_assistant_index.filter(|&last_idx| {
            let entry = &entries[last_idx];
            if !assistant_has_text(entry) {
                return false;
            }
            if entry.meta.has_tool_calls {
                return false;
            }
            !tool_indices.iter().any(|&ti| ti > last_idx)
        });

        let last_stop =
            last_assistant_index.and_then(|idx| entries[idx].meta.stop_reason.as_deref());
        let last_has_err = last_assistant_index.is_some_and(|idx| {
            matches!(
                &entries[idx].kind,
                TranscriptEntryKind::Assistant { error: Some(_), .. }
            )
        });

        let outcome = if is_live_turn {
            TurnOutcome::Running
        } else if let Some(saved) = matched_saved {
            saved.outcome
        } else if last_stop == Some("error") || last_has_err {
            TurnOutcome::Error
        } else if last_stop == Some("aborted") {
            TurnOutcome::Interrupted
        } else if last_stop == Some("length") {
            TurnOutcome::Incomplete
        } else if final_reply_index.is_some() || !tool_indices.is_empty() {
            TurnOutcome::Completed
        } else {
            TurnOutcome::Unknown
        };

        let started_at_ms = if is_live_turn {
            turn_store.active_started_at_ms.or_else(|| {
                raw.root_index
                    .and_then(|ri| entries[ri].meta.timestamp_ms)
                    .or_else(|| first_assistant_index.and_then(|ai| entries[ai].meta.timestamp_ms))
            })
        } else {
            matched_saved.map(|s| s.started_at).or_else(|| {
                raw.root_index
                    .and_then(|ri| entries[ri].meta.timestamp_ms)
                    .or_else(|| first_assistant_index.and_then(|ai| entries[ai].meta.timestamp_ms))
            })
        };

        let ended_at_ms = if is_live_turn {
            None
        } else {
            matched_saved.map(|s| s.ended_at).or_else(|| {
                last_assistant_index.and_then(|ai| {
                    let m = &entries[ai].meta;
                    m.timestamp_ms
                        .map(|ts| ts.saturating_add(m.duration_ms.unwrap_or(0) as i64))
                })
            })
        };

        let tool_ms = if is_live_turn {
            let mut intervals = turn_store.active_tool_intervals.clone();
            for &start in turn_store.active_tool_starts.values() {
                intervals.push((start, now_ms));
            }
            if intervals.is_empty() && has_tool_dur_fallback {
                Some(tool_dur_fallback_ms.round() as i64)
            } else {
                Some(union_ms(&intervals))
            }
        } else if tool_indices.is_empty() {
            Some(0)
        } else {
            matched_saved
                .and_then(|s| s.tool_ms)
                .or_else(|| has_tool_dur_fallback.then(|| tool_dur_fallback_ms.round() as i64))
        };

        if is_live_turn && let Some(req_at) = turn_store.pending_request_at_ms {
            llm_intervals.push((req_at, now_ms));
        }
        let llm_ms = (!llm_intervals.is_empty()).then(|| union_ms(&llm_intervals));

        let mut ttft_sum = 0.0_f64;
        let mut ttft_cnt = 0usize;
        let mut out_sum = 0.0_f64;
        let mut dur_sum = 0.0_f64;
        for &idx in &raw.item_indices {
            let entry = &entries[idx];
            if let Some(step_key) = item_message_key(entry)
                && let Some(step) = turn_store.step_metrics.get(&step_key)
            {
                if step.stop_reason.as_deref() == Some("error") {
                    continue;
                }
                if let Some(ttft) = step.ttft_ms {
                    ttft_sum += ttft;
                    ttft_cnt += 1;
                }
                if let (Some(toks), Some(dur)) = (step.output_tokens, step.duration_ms)
                    && toks > 0
                    && dur > 0.0
                {
                    out_sum += toks as f64;
                    dur_sum += dur;
                }
            } else if matches!(entry.kind, TranscriptEntryKind::Assistant { .. })
                && entry.meta.stop_reason.as_deref() != Some("error")
                && let (Some(toks), Some(dur)) = (entry.meta.output_tokens, entry.meta.duration_ms)
                && toks > 0
                && dur > 0
            {
                out_sum += toks as f64;
                dur_sum += dur as f64;
            }
        }
        let llm_metrics = TurnLlmMetrics {
            ttft_ms: (ttft_cnt > 0).then(|| ttft_sum / ttft_cnt as f64),
            tps: (out_sum > 0.0 && dur_sum > 0.0).then(|| out_sum / (dur_sum / 1_000.0)),
        };

        let has_process = matches!(
            outcome,
            TurnOutcome::Error | TurnOutcome::Interrupted | TurnOutcome::Incomplete
        ) || !tool_indices.is_empty()
            || any_error_stop
            || any_thinking
            || text_assistant_count > 1;

        let turn_key = first_assistant_index
            .and_then(|ai| item_message_key(&entries[ai]))
            .or_else(|| raw.root_index.and_then(|ri| item_message_key(&entries[ri])))
            .unwrap_or_else(|| format!("turn:{}", raw.item_indices[0]));

        if has_process {
            ordinal_counter += 1;
        }
        let turn_slot = result.turns.len();
        for &idx in &raw.item_indices {
            result.turn_by_item.insert(idx, turn_slot);
        }
        for tid in &tool_ids {
            tool_to_turn.insert(tid.clone(), turn_slot);
        }
        result.turns.push(DerivedTurn {
            key: turn_key,
            ordinal: if has_process { ordinal_counter } else { 0 },
            root_index: raw.root_index,
            item_indices: raw.item_indices,
            first_assistant_index,
            last_assistant_index,
            latest_text_index,
            final_reply_index,
            tool_indices,
            tool_ids,
            started_at_ms,
            ended_at_ms,
            outcome,
            tool_ms,
            llm_ms,
            llm_metrics,
            has_process,
            delegates: DelegateCounts::default(),
        });
    }

    let anchor_enabled = cfg.collapse_turns != TidyCollapseTurns::Off;
    let mut parsed_notices = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        if let TranscriptEntryKind::Custom {
            entry: raw_entry,
            fallback,
            is_message: true,
        } = &entry.kind
            && let Some(notice) =
                parse_delegate_notice(idx, raw_entry, fallback, entry.meta.timestamp_ms)
        {
            parsed_notices.push(notice);
        }
    }
    parsed_notices.sort_by_key(|n| (n.timestamp_ms, n.transcript_index));

    let mut latest_run_status: HashMap<usize, HashMap<String, String>> = HashMap::new();
    for notice in &parsed_notices {
        let mut resolved_origins: Vec<Option<String>> = Vec::with_capacity(notice.runs.len());
        for run in &notice.runs {
            let launcher = run.origin.as_deref().map(|orig| {
                result
                    .parent_of
                    .get(orig)
                    .cloned()
                    .unwrap_or_else(|| orig.to_string())
            });
            if let Some(ref tid) = launcher
                && let Some(&turn_slot) = tool_to_turn.get(tid)
            {
                latest_run_status
                    .entry(turn_slot)
                    .or_default()
                    .insert(run.run_id.clone(), run.status.clone());
            }
            resolved_origins.push(launcher);
        }

        if anchor_enabled && resolved_origins.iter().all(Option::is_some) {
            let mut turns_hit: HashSet<usize> = HashSet::new();
            for orig in resolved_origins.iter().flatten() {
                if let Some(&slot) = tool_to_turn.get(orig) {
                    turns_hit.insert(slot);
                } else {
                    turns_hit.clear();
                    break;
                }
            }
            if turns_hit.len() == 1 {
                let slot = *turns_hit.iter().next().unwrap();
                let turn_tool_ids = &result.turns[slot].tool_ids;
                let last_launcher = resolved_origins
                    .into_iter()
                    .flatten()
                    .max_by_key(|tid| turn_tool_ids.iter().position(|x| x == tid).unwrap_or(0));
                if let Some(target_tid) = last_launcher {
                    result
                        .claimed_notice_indices
                        .insert(notice.transcript_index);
                    result
                        .anchored_by_tool
                        .entry(target_tid)
                        .or_default()
                        .push(notice.clone());
                }
            }
        }
    }

    for (turn_slot, statuses) in latest_run_status {
        let mut counts = DelegateCounts::default();
        for status in statuses.values() {
            match status.as_str() {
                "completed" => counts.completed += 1,
                "failed" => counts.failed += 1,
                _ => counts.other += 1,
            }
        }
        if let Some(turn) = result.turns.get_mut(turn_slot) {
            turn.delegates = counts;
        }
    }

    result
}

pub(crate) fn is_turn_folded(turn_store: &TurnStore, cfg: &TidyConfig, turn: &DerivedTurn) -> bool {
    let mode = cfg.collapse_turns;
    if mode == TidyCollapseTurns::Off {
        return false;
    }
    if let Some(&open) = turn_store.open_overrides.get(&turn.key) {
        return !open;
    }
    mode == TidyCollapseTurns::Live || turn.outcome != TurnOutcome::Running
}

fn failed_last_index(entries: &[TranscriptEntry], turn: &DerivedTurn) -> Option<usize> {
    let idx = turn.last_assistant_index?;
    let entry = entries.get(idx)?;
    let stop = entry.meta.stop_reason.as_deref();
    let has_err = matches!(
        entry.kind,
        TranscriptEntryKind::Assistant { error: Some(_), .. }
    );
    (has_err || matches!(stop, Some("error" | "aborted" | "length"))).then_some(idx)
}

fn format_turn_duration(ms: Option<i64>) -> String {
    let Some(ms) = ms else {
        return "—".to_string();
    };
    let secs = ((ms.max(0) as f64) / 1_000.0).round() as u64;
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

pub(crate) fn format_turn_metrics(metrics: TurnLlmMetrics) -> String {
    let mut parts = Vec::new();
    if let Some(ttft) = metrics.ttft_ms
        && ttft.is_finite()
        && ttft >= 0.0
    {
        parts.push(format!("TTFT {}", format_ttft(ttft)));
    }
    if let Some(tps) = metrics.tps
        && tps.is_finite()
        && tps > 0.0
    {
        parts.push(format_tps(tps));
    }
    parts.join(" · ")
}

pub(crate) fn reply_label(provider: Option<&str>, model: Option<&str>, icons: bool) -> String {
    let name = model
        .filter(|s| !s.is_empty())
        .or_else(|| provider.filter(|s| !s.is_empty()))
        .unwrap_or("agent");
    if icons {
        format!("{} {name}", provider_icon(provider))
    } else {
        name.to_string()
    }
}

#[allow(clippy::too_many_arguments)]
fn render_turn_summary_block(
    cfg: &TidyConfig,
    entries: &[TranscriptEntry],
    turn: &DerivedTurn,
    folded: bool,
    width: usize,
    env: &TuiLayoutEnv<'_>,
    host: &dyn TuiHost,
) -> RenderedBlock {
    let theme = host.theme();
    let pad = env.pad;
    let width_usize = width.max(1);
    let ascii = env.icon_set == PresentationIconSet::Ascii || theme.ascii_only();
    let icons = cfg.icons && !ascii;
    let total_ms = turn
        .started_at_ms
        .map(|s| turn.ended_at_ms.unwrap_or(env.now_ms).saturating_sub(s));
    let hovered = is_spot_hovered(env.hovered_spot.as_ref(), ACTION_TURN_HEADER, &turn.key);
    let marker = if folded {
        if hovered {
            if ascii { ">" } else { "▶" }
        } else if ascii {
            ">"
        } else {
            "▸"
        }
    } else if ascii {
        "v"
    } else {
        "▾"
    };

    let muted = theme.fg(ThemeToken::Muted);
    let error = theme.fg(ThemeToken::Error);
    let accent = theme.fg(ThemeToken::Accent);
    let sep = if ascii { " | " } else { " · " };

    let mut plain_parts: Vec<Vec<Span<'static>>> = Vec::new();
    let mut glyph_parts: Vec<Vec<Span<'static>>> = Vec::new();
    let push_pair = |plain_parts: &mut Vec<Vec<Span<'static>>>,
                     glyph_parts: &mut Vec<Vec<Span<'static>>>,
                     plain: Vec<Span<'static>>,
                     glyphed: Vec<Span<'static>>| {
        plain_parts.push(plain);
        glyph_parts.push(glyphed);
    };
    let push_same = |plain_parts: &mut Vec<Vec<Span<'static>>>,
                     glyph_parts: &mut Vec<Vec<Span<'static>>>,
                     spans: Vec<Span<'static>>| {
        plain_parts.push(spans.clone());
        glyph_parts.push(spans);
    };

    let verb = if turn.outcome == TurnOutcome::Running {
        "running"
    } else {
        "took"
    };
    let lead_style = if turn.outcome == TurnOutcome::Running {
        accent
    } else {
        muted
    };
    push_same(
        &mut plain_parts,
        &mut glyph_parts,
        vec![Span::styled(
            format!("{marker} {verb} {}", format_turn_duration(total_ms)),
            lead_style,
        )],
    );

    if !matches!(
        turn.outcome,
        TurnOutcome::Completed | TurnOutcome::Running | TurnOutcome::Unknown
    ) {
        push_same(
            &mut plain_parts,
            &mut glyph_parts,
            vec![Span::styled(turn.outcome.as_str().to_string(), error)],
        );
    }

    let llm_failures = turn
        .item_indices
        .iter()
        .filter(|&&idx| {
            entries.get(idx).is_some_and(|e| {
                matches!(e.kind, TranscriptEntryKind::Assistant { .. })
                    && (e.meta.stop_reason.as_deref() == Some("error")
                        || matches!(
                            e.kind,
                            TranscriptEntryKind::Assistant { error: Some(_), .. }
                        ))
            })
        })
        .count();
    if llm_failures > 0 {
        push_same(
            &mut plain_parts,
            &mut glyph_parts,
            vec![Span::styled(format!("{llm_failures} LLM failed"), error)],
        );
    }

    if folded {
        let mut failed_tools = 0usize;
        let mut nested_failed = 0usize;
        for &ti in &turn.tool_indices {
            if let Some(TranscriptEntry {
                kind:
                    TranscriptEntryKind::Tool {
                        render_result,
                        state,
                        ..
                    },
                ..
            }) = entries.get(ti)
            {
                let is_err = matches!(state, TranscriptToolState::Failed(_))
                    || render_result
                        .as_ref()
                        .and_then(|r| r.get("isError"))
                        .and_then(serde_json::Value::as_bool)
                        == Some(true);
                if is_err {
                    failed_tools += 1;
                }
                if let Some(run) = nested_run_of(render_result.as_ref()) {
                    nested_failed += run.calls.iter().filter(|c| c.status.failed()).count();
                }
            }
        }
        if failed_tools > 0 {
            push_same(
                &mut plain_parts,
                &mut glyph_parts,
                vec![Span::styled(format!("{failed_tools} failed"), error)],
            );
        }
        if nested_failed > 0 {
            push_same(
                &mut plain_parts,
                &mut glyph_parts,
                vec![Span::styled(
                    format!("{nested_failed} nested failed"),
                    error,
                )],
            );
        }
    }

    if turn.delegates.failed > 0 {
        let noun = if turn.delegates.failed == 1 {
            "sub-agent"
        } else {
            "sub-agents"
        };
        push_same(
            &mut plain_parts,
            &mut glyph_parts,
            vec![Span::styled(
                format!("{} {noun} failed", turn.delegates.failed),
                error,
            )],
        );
    }

    let answer_provider = turn
        .final_reply_index
        .or(turn.last_assistant_index)
        .and_then(|idx| entries.get(idx))
        .and_then(|e| e.meta.provider.as_deref())
        .or_else(|| (!env.active_provider.is_empty()).then_some(env.active_provider));
    let llm_text = format!("LLM {}", format_turn_duration(turn.llm_ms));
    let p_icon = provider_icon(answer_provider);
    push_pair(
        &mut plain_parts,
        &mut glyph_parts,
        vec![Span::styled(llm_text.clone(), muted)],
        vec![Span::styled(format!("{p_icon} {llm_text}"), muted)],
    );
    push_same(
        &mut plain_parts,
        &mut glyph_parts,
        vec![Span::styled(
            format!("tools {}", format_turn_duration(turn.tool_ms)),
            muted,
        )],
    );

    let mut sub_parts = Vec::new();
    if turn.delegates.completed > 0 {
        sub_parts.push(format!("{} completed", turn.delegates.completed));
    }
    if turn.delegates.other > 0 {
        sub_parts.push(format!("{} cancelled", turn.delegates.other));
    }
    if !sub_parts.is_empty() {
        push_same(
            &mut plain_parts,
            &mut glyph_parts,
            vec![Span::styled(
                format!("sub-agents {}", sub_parts.join(", ")),
                muted,
            )],
        );
    }

    if folded {
        let call_count = turn.tool_indices.len();
        push_same(
            &mut plain_parts,
            &mut glyph_parts,
            vec![Span::styled(format!("{call_count} calls"), muted)],
        );
        let mut counts: Vec<(String, usize)> = Vec::new();
        let mut nested_counts: HashMap<String, Vec<(String, usize)>> = HashMap::new();
        for &ti in &turn.tool_indices {
            if let Some(TranscriptEntry {
                kind:
                    TranscriptEntryKind::Tool {
                        name,
                        render_result,
                        ..
                    },
                ..
            }) = entries.get(ti)
            {
                let kind = tool_kind_name(name).to_string();
                if let Some((_, c)) = counts.iter_mut().find(|(k, _)| k == &kind) {
                    *c += 1;
                } else {
                    counts.push((kind.clone(), 1));
                }
                if let Some(run) = nested_run_of(render_result.as_ref()) {
                    let owner = nested_counts.entry(kind).or_default();
                    for call in run.calls {
                        let nk = tool_kind_name(&call.name).to_string();
                        if let Some((_, nc)) = owner.iter_mut().find(|(k, _)| k == &nk) {
                            *nc += 1;
                        } else {
                            owner.push((nk, 1));
                        }
                    }
                }
            }
        }
        for (kind, count) in counts {
            let inside = nested_counts
                .get(&kind)
                .filter(|v| !v.is_empty())
                .map(|v| {
                    let s = v
                        .iter()
                        .map(|(k, c)| format!("{k}×{c}"))
                        .collect::<Vec<_>>()
                        .join(" ");
                    format!(" ({s})")
                })
                .unwrap_or_default();
            let word = format!("{kind}×{count}{inside}");
            push_pair(
                &mut plain_parts,
                &mut glyph_parts,
                vec![Span::styled(word.clone(), muted)],
                vec![
                    Span::styled(
                        format!("{} ", tool_kind_icon(&kind)),
                        tool_color_style(cfg, &kind, theme),
                    ),
                    Span::styled(word, muted),
                ],
            );
        }
    }

    let join_parts = |parts: Vec<Vec<Span<'static>>>| -> Vec<Span<'static>> {
        let mut out = Vec::new();
        if pad > 0 {
            out.push(Span::raw(" ".repeat(pad)));
        }
        for (idx, part) in parts.into_iter().enumerate() {
            if idx > 0 {
                out.push(Span::styled(sep, muted));
            }
            out.extend(part);
        }
        out
    };

    let glyph_row = join_parts(glyph_parts);
    let plain_row = join_parts(plain_parts);
    let chosen = if icons && spans_width(&glyph_row) <= width_usize {
        glyph_row
    } else {
        clip_spans_to_width(plain_row, width_usize, ascii)
    };
    let line = if hovered {
        hover_band_line(Line::from(chosen), width_usize, theme)
    } else {
        Line::from(chosen)
    };
    let spot = make_spot(
        0,
        pad,
        width_usize.max(pad + 1),
        ACTION_TURN_HEADER,
        turn.key.clone(),
        TuiHoverBand::FullLine,
    );
    RenderedBlock {
        transcript_index: turn.first_assistant_index,
        extension_index: None,
        group_key: None,
        lines: Arc::new(vec![line]),
        spots: Arc::new(vec![spot]),
        background_spans: Arc::new(Vec::new()),
        is_prompt_boundary: false,
        working: false,
        gap_before: None,
        host_attachments: None,
    }
}

fn apply_open_turn_rail(
    block: &RenderedBlock,
    pad: usize,
    rail_style: Style,
    ascii: bool,
    host: &dyn TuiHost,
) -> RenderedBlock {
    let rail_glyph = if ascii { "|" } else { "│" };
    let pad_str = " ".repeat(pad);
    let new_lines: Vec<Line<'static>> = block
        .lines
        .iter()
        .map(|line| {
            let mut spans = Vec::with_capacity(line.spans.len() + 2);
            if pad > 0 {
                spans.push(Span::raw(pad_str.clone()));
            }
            spans.push(Span::styled(rail_glyph, rail_style));
            let mut remaining_pad = pad;
            for sp in &line.spans {
                if remaining_pad > 0 {
                    let s = sp.content.as_ref();
                    let lead_spaces = s.bytes().take_while(|&b| b == b' ').count();
                    let take = lead_spaces.min(remaining_pad);
                    remaining_pad -= take;
                    let rest = &s[take..];
                    if !rest.is_empty() {
                        spans.push(Span::styled(rest.to_string(), sp.style));
                    }
                } else {
                    spans.push(sp.clone());
                }
            }
            Line::from(spans)
        })
        .collect();
    let new_spots: Vec<TuiSpot> = block
        .spots
        .iter()
        .cloned()
        .map(|mut s| {
            s.col_start = s.col_start.saturating_add(1);
            s.col_end = s.col_end.saturating_add(1);
            s
        })
        .collect();
    let host_attachments = host.transform_attachments(
        block.host_attachments.clone(),
        AttachmentTransform {
            col_offset: 1,
            ..AttachmentTransform::default()
        },
    );
    RenderedBlock {
        lines: Arc::new(new_lines),
        spots: Arc::new(new_spots),
        gap_before: Some(0),
        host_attachments,
        ..block.clone()
    }
}

fn open_turn_rail_spacer(pad: usize, rail_style: Style, ascii: bool) -> RenderedBlock {
    let mut spans = Vec::new();
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    spans.push(Span::styled(if ascii { "|" } else { "│" }, rail_style));
    RenderedBlock {
        transcript_index: None,
        extension_index: None,
        group_key: None,
        lines: Arc::new(vec![Line::from(spans)]),
        spots: Arc::new(Vec::new()),
        background_spans: Arc::new(Vec::new()),
        is_prompt_boundary: false,
        working: false,
        gap_before: Some(0),
        host_attachments: None,
    }
}

/// Renders a settled final assistant reply with TS `finalReplyStyle` framing (`frame` or `rail`).
#[allow(clippy::too_many_arguments)]
fn render_final_reply_block(
    ui_state: &TidyUiState,
    cfg: &TidyConfig,
    entries: &[TranscriptEntry],
    index: usize,
    turn: &DerivedTurn,
    rail_open: bool,
    width: usize,
    env: &TuiLayoutEnv<'_>,
    host: &dyn TuiHost,
) -> Option<RenderedBlock> {
    let frame_style = cfg.final_reply_style.resolve(cfg.style)?;
    if turn.outcome == TurnOutcome::Running {
        return None;
    }
    let entry = entries.get(index)?;
    let TranscriptEntryKind::Assistant {
        text,
        segments,
        streaming,
        error,
        ..
    } = &entry.kind
    else {
        return None;
    };
    if *streaming {
        return None;
    }

    let reply_markdown = if !segments.is_empty() {
        segments
            .iter()
            .filter_map(|seg| match seg {
                TranscriptAssistantSegment::Text(t) => Some(t.as_str()),
                TranscriptAssistantSegment::Thinking(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n")
            .trim()
            .to_string()
    } else {
        text.trim().to_string()
    };
    if reply_markdown.is_empty() {
        return None;
    }

    let theme = host.theme();
    let pad = env.pad;
    let width_usize = width.max(1);
    let available = width_usize.saturating_sub(pad.saturating_mul(2)).max(6);
    let inner_w = available.saturating_sub(4).max(1);
    let ascii = env.icon_set == PresentationIconSet::Ascii || theme.ascii_only();
    let icons = cfg.icons && !ascii;
    let is_closed_frame = frame_style == TidyStyle::Frame;
    let border_style =
        theme.resolve_color_or(&cfg.message_border_colors.assistant, ThemeToken::Border);

    let chip_prefix = format!("reply:{index}");
    let hovered_chip = hovered_copy_chip_id(env.hovered_spot.as_ref());
    let copied_chip = ui_state
        .active_copied_chip(Instant::now())
        .map(|(id, _)| id);

    let rendered = host.render_markdown(
        &reply_markdown,
        MarkdownOpts {
            width: Some(inner_w),
            padding_x: 0,
            padding_y: 0,
            code_block_indent: env.code_block_indent,
            default_style: None,
            hyperlinks: env.hyperlinks,
            streaming: false,
            allow_mermaid: true,
            show_images: env.show_images,
            chip_prefix: Some(&chip_prefix),
            run_middleware: true,
        },
    );

    let (mut body_lines, leading_blank) = trim_blank_line_edges_with_offset(rendered.lines);
    let md_body_len = body_lines.len();
    if let Some(err) = error.as_deref().filter(|e| !e.trim().is_empty()) {
        if !body_lines.is_empty() {
            body_lines.push(Line::default());
        }
        body_lines.push(Line::from(Span::styled(
            err.to_string(),
            theme.fg(ThemeToken::Error),
        )));
    }
    if body_lines.is_empty() {
        body_lines.push(Line::default());
    }

    let provider = entry
        .meta
        .provider
        .as_deref()
        .or_else(|| (!env.active_provider.is_empty()).then_some(env.active_provider));
    let model = entry
        .meta
        .model
        .as_deref()
        .or_else(|| (!env.active_model.is_empty()).then_some(env.active_model));
    let identity = vec![Span::styled(
        reply_label(provider, model, icons),
        theme.fg(ThemeToken::Accent),
    )];

    let time_part = entry
        .meta
        .timestamp_ms
        .map(|ts| format_message_time(ts, &cfg.message_time_format, env.now_ms))
        .filter(|s| !s.is_empty());
    let metrics_part = if cfg.reply_metrics {
        let m = format_turn_metrics(turn.llm_metrics);
        (!m.is_empty()).then_some(m)
    } else {
        None
    };

    let (mut title_spans, lead) = message_header_spans(
        theme,
        border_style,
        identity,
        time_part.as_deref(),
        cfg.message_header_style,
        available,
    );
    if let Some(metrics) = metrics_part {
        let muted = theme.fg(ThemeToken::Muted);
        if time_part.is_some() {
            title_spans.push(Span::styled(if ascii { " | " } else { " · " }, muted));
        } else if !title_spans.is_empty() {
            title_spans.push(Span::raw(" "));
        }
        title_spans.push(Span::styled(metrics, muted));
    }

    let reply_chip_id = format!("{chip_prefix}:all");
    let chip_hovered = hovered_chip.as_deref() == Some(reply_chip_id.as_str());
    let chip_copied = copied_chip.as_deref() == Some(reply_chip_id.as_str());

    let mut opts = TidyFrameOptions::new(frame_style, available, pad, border_style);
    opts.lead = lead;
    opts.title_spans = title_spans;
    opts.copy_chip = Some((reply_chip_id, reply_markdown));
    opts.icons = icons;
    opts.ascii = ascii;
    opts.padding_y = if is_closed_frame { FRAME_PADDING_Y } else { 0 };
    opts.chip_hovered = chip_hovered;
    opts.chip_copied = chip_copied;

    let (mut frame_lines, mut spots) = render_tidy_frame_lines(body_lines, &opts, theme);
    let body_row_offset = 1 + opts.padding_y;
    let body_row_end = frame_lines.len().saturating_sub(1 + opts.padding_y);
    let body_col_offset = pad + 2;

    // Place blockquote copy chips (inside the quote line for closed frames so the outer frame wall
    // stays unbroken, or in the open left gutter for rail style) and shift remaining spots.
    for spot in rendered.spots {
        if spot.line < leading_blank {
            continue;
        }
        let body_row = spot.line - leading_blank;
        let line_idx = body_row_offset + body_row;
        if spot.action_id == ACTION_QUOTE_CHIP {
            if let Some((q_chip_id, q_text)) = decode_copy_chip_payload(&spot.payload) {
                let is_copied = copied_chip.as_deref() == Some(q_chip_id.as_str());
                let is_hovered = hovered_chip.as_deref() == Some(q_chip_id.as_str());
                let glyph = if is_copied { COPIED_CHIP } else { COPY_CHIP };
                let chip_style = if is_copied {
                    theme.fg(ThemeToken::Success)
                } else if is_hovered {
                    let mut st = theme.fg(ThemeToken::Accent).add_modifier(Modifier::BOLD);
                    if let Some(bg) = theme.bg(ThemeBgToken::SelectedBg) {
                        st = st.bg(bg);
                    }
                    st
                } else {
                    theme.fg(ThemeToken::Muted)
                };
                if is_closed_frame {
                    if let Some((target_line, col_start, col_end)) = place_closed_frame_quote_chip(
                        &mut frame_lines,
                        line_idx,
                        body_row_end,
                        inner_w,
                        body_col_offset,
                        ascii,
                        glyph,
                        chip_style,
                    ) {
                        spots.push(make_copy_chip_spot(
                            target_line,
                            col_start,
                            col_end,
                            &q_chip_id,
                            &q_text,
                        ));
                    }
                } else if let Some(line) = frame_lines.get_mut(line_idx)
                    && splice_rail_quote_chip(line, glyph, chip_style)
                {
                    let chip_w = UnicodeWidthStr::width(glyph);
                    spots.push(make_copy_chip_spot(
                        line_idx,
                        pad + 1,
                        pad + 1 + chip_w,
                        &q_chip_id,
                        &q_text,
                    ));
                }
            }
        } else {
            let mut shifted = spot;
            shifted.line = line_idx;
            shifted.col_start += body_col_offset;
            shifted.col_end += body_col_offset;
            spots.push(shifted);
        }
    }

    if rail_open && !ascii {
        join_box_corners(&mut frame_lines, true, false, border_style);
        if !is_closed_frame {
            let last_idx = frame_lines.len().saturating_sub(1);
            for line in frame_lines.iter_mut().take(last_idx).skip(1) {
                paint_rail_side_cell(line, pad, border_style);
            }
            close_bottom_rail_corner(&mut frame_lines, border_style);
        }
    }

    let host_attachments = host.transform_attachments(
        rendered.host_attachments,
        opts.attachment_transform(leading_blank, Some(md_body_len)),
    );
    Some(RenderedBlock {
        transcript_index: Some(index),
        extension_index: None,
        group_key: None,
        lines: Arc::new(frame_lines),
        spots: Arc::new(spots),
        background_spans: Arc::new(Vec::new()),
        is_prompt_boundary: true,
        working: false,
        gap_before: None,
        host_attachments,
    })
}

fn split_closed_frame_row(
    line: &Line<'static>,
    side_str: &str,
) -> Option<(Vec<Span<'static>>, Vec<Span<'static>>, Vec<Span<'static>>)> {
    let left_idx = (0..line.spans.len().saturating_sub(1))
        .find(|&i| line.spans[i].content == side_str && line.spans[i + 1].content == " ")?;
    let right_idx = (left_idx + 3..line.spans.len())
        .rev()
        .find(|&i| line.spans[i].content == side_str && line.spans[i - 1].content == " ")?;
    let left = line.spans[..=left_idx + 1].to_vec();
    let middle = line.spans[(left_idx + 2)..(right_idx - 1)].to_vec();
    let right = line.spans[(right_idx - 1)..].to_vec();
    Some((left, middle, right))
}

fn trim_trailing_space_spans(spans: &mut Vec<Span<'static>>) {
    while let Some(last) = spans.last_mut() {
        let trimmed = last.content.trim_end_matches(' ');
        if trimmed.is_empty() {
            spans.pop();
        } else {
            if trimmed.len() != last.content.len() {
                last.content = trimmed.to_string().into();
            }
            break;
        }
    }
}

fn is_closed_frame_quote_row(line: &Line<'static>, side_str: &str) -> bool {
    let Some((_, middle, _)) = split_closed_frame_row(line, side_str) else {
        return false;
    };
    middle
        .iter()
        .find(|s| !s.content.is_empty())
        .is_some_and(|s| s.content.starts_with('│'))
}

#[allow(clippy::too_many_arguments)]
fn place_closed_frame_quote_chip(
    frame_lines: &mut [Line<'static>],
    quote_start: usize,
    body_end: usize,
    content_w: usize,
    body_col_offset: usize,
    ascii: bool,
    glyph: &str,
    chip_style: Style,
) -> Option<(usize, usize, usize)> {
    if quote_start >= body_end || quote_start >= frame_lines.len() {
        return None;
    }
    let side_str = if ascii { "|" } else { "│" };
    let chip_w = UnicodeWidthStr::width(glyph);
    let needed = 1 + chip_w;
    if chip_w == 0 || content_w < needed + 3 {
        return None;
    }

    let limit = body_end.min(frame_lines.len());
    let mut quote_end = quote_start + 1;
    while quote_end < limit && is_closed_frame_quote_row(&frame_lines[quote_end], side_str) {
        quote_end += 1;
    }

    let try_place_on = |line: &mut Line<'static>, allow_clip: bool| -> Option<(usize, usize)> {
        let (left, mut body, right) = split_closed_frame_row(line, side_str)?;
        trim_trailing_space_spans(&mut body);
        let mut used_w = spans_width(&body);
        if used_w + needed > content_w {
            if !allow_clip {
                return None;
            }
            body = clip_spans_to_width(body, content_w - needed, ascii);
            trim_trailing_space_spans(&mut body);
            used_w = spans_width(&body);
            if used_w + needed > content_w {
                return None;
            }
        }
        let col_start = body_col_offset + used_w + 1;
        let col_end = col_start + chip_w;
        let fill = content_w.saturating_sub(used_w + needed);
        let mut spans = Vec::with_capacity(left.len() + body.len() + right.len() + 3);
        spans.extend(left);
        spans.extend(body);
        spans.push(Span::raw(" "));
        spans.push(Span::styled(glyph.to_string(), chip_style));
        if fill > 0 {
            spans.push(Span::raw(" ".repeat(fill)));
        }
        spans.extend(right);
        *line = Line::from(spans);
        Some((col_start, col_end))
    };

    if let Some((col_start, col_end)) = try_place_on(&mut frame_lines[quote_start], false) {
        return Some((quote_start, col_start, col_end));
    }
    for row in ((quote_start + 1)..quote_end).rev() {
        if let Some((col_start, col_end)) = try_place_on(&mut frame_lines[row], false) {
            return Some((row, col_start, col_end));
        }
    }
    try_place_on(&mut frame_lines[quote_start], true)
        .map(|(col_start, col_end)| (quote_start, col_start, col_end))
}

fn splice_rail_quote_chip(line: &mut Line<'static>, glyph: &str, chip_style: Style) -> bool {
    for idx in 0..line.spans.len() {
        if line.spans[idx].content == "  " {
            line.spans[idx] = Span::raw(" ");
            line.spans
                .insert(idx + 1, Span::styled(glyph.to_string(), chip_style));
            return true;
        }
    }
    false
}

fn splice_padded_quote_chip(
    line: &mut Line<'static>,
    pad: usize,
    glyph: &str,
    chip_style: Style,
) -> bool {
    if pad == 0 {
        return false;
    }
    if let Some(first) = line.spans.first_mut()
        && first.content.len() >= pad
        && first.content.bytes().take(pad).all(|b| b == b' ')
    {
        let rest = first.content[pad..].to_string();
        let orig_style = first.style;
        let mut prefix = Vec::new();
        if pad > 1 {
            prefix.push(Span::raw(" ".repeat(pad - 1)));
        }
        prefix.push(Span::styled(glyph.to_string(), chip_style));
        if !rest.is_empty() {
            prefix.push(Span::styled(rest, orig_style));
        }
        let tail = line.spans.split_off(1);
        line.spans = prefix;
        line.spans.extend(tail);
        return true;
    }
    false
}

fn paint_rail_side_cell(line: &mut Line<'static>, pad: usize, border_style: Style) {
    let mut col = 0usize;
    for idx in 0..line.spans.len() {
        let w = UnicodeWidthStr::width(line.spans[idx].content.as_ref());
        if col == pad && line.spans[idx].content.starts_with(' ') {
            let rest = line.spans[idx].content[1..].to_string();
            let orig_style = line.spans[idx].style;
            line.spans[idx] = Span::styled("│", border_style);
            if !rest.is_empty() {
                line.spans.insert(idx + 1, Span::styled(rest, orig_style));
            }
            return;
        }
        col += w;
    }
}

/// Renders anchored sub-agent delegate notice rows directly under their launching tool call.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_anchored_notice_rows(
    ui_state: &TidyUiState,
    cfg: &TidyConfig,
    notices: &[AnchoredDelegateNotice],
    only_failures: bool,
    row_prefix: &str,
    pad_col: usize,
    width: usize,
    env: &TuiLayoutEnv<'_>,
    host: &dyn TuiHost,
) -> (
    Vec<Line<'static>>,
    Vec<TuiSpot>,
    Option<Arc<dyn Any + Send + Sync>>,
) {
    let theme = host.theme();
    let ascii = env.icon_set == PresentationIconSet::Ascii || theme.ascii_only();
    let icons = cfg.icons && !ascii;
    let mut lines = Vec::new();
    let mut spots = Vec::new();
    let mut attachment_parts: Vec<Arc<dyn Any + Send + Sync>> = Vec::new();
    let prefix_w = UnicodeWidthStr::width(row_prefix);
    let room = width.saturating_sub(prefix_w + 4).max(8);

    for notice in notices {
        let label = notice_label(DELEGATE_NOTICE_TYPE, &notice.entry);
        let tone = label.as_ref().and_then(|l| l.tone);
        if only_failures && tone != Some(NoticeTone::Error) {
            continue;
        }
        let open = ui_state
            .runtime
            .read()
            .ok()
            .is_some_and(|rt| rt.turn_store.open_notices.contains(&notice.key));
        let hovered = is_spot_hovered(env.hovered_spot.as_ref(), ACTION_NOTICE_ROW, &notice.key);
        let arrow = if open {
            if ascii { "v" } else { "▾" }
        } else if hovered {
            if ascii { ">" } else { "▶" }
        } else if ascii {
            ">"
        } else {
            "▸"
        };
        let (glyph, tone_style) = match tone {
            Some(NoticeTone::Error) => (if ascii { "x" } else { "✗" }, theme.fg(ThemeToken::Error)),
            Some(NoticeTone::Warning) => {
                (if ascii { "!" } else { "⊘" }, theme.fg(ThemeToken::Warning))
            }
            Some(NoticeTone::Success) => {
                (if ascii { "+" } else { "✓" }, theme.fg(ThemeToken::Success))
            }
            _ => (if ascii { "-" } else { "·" }, theme.fg(ThemeToken::Muted)),
        };

        let mut head = vec![
            Span::raw(row_prefix.to_string()),
            Span::styled(format!("{arrow} "), theme.fg(ThemeToken::Accent)),
            Span::styled(format!("{glyph} "), tone_style),
        ];
        if icons {
            head.push(Span::styled(format!("{DELEGATE_AGENT_ICON} "), tone_style));
        }
        if let Some(ref lbl) = label {
            if let Some(ref name) = lbl.name {
                head.push(Span::styled(name.clone(), theme.fg(ThemeToken::Text)));
                if lbl.status.is_some() {
                    head.push(Span::raw(" "));
                }
            }
            if let Some(ref st) = lbl.status {
                head.push(Span::styled(st.clone(), tone_style));
            }
        } else {
            head.push(Span::styled("sub-agent", theme.fg(ThemeToken::Muted)));
        }

        let row_idx = lines.len();
        let line = if hovered {
            hover_band_line(Line::from(head), width, theme)
        } else {
            Line::from(clip_spans_to_width(head, width, ascii))
        };
        lines.push(line);
        spots.push(make_spot(
            row_idx,
            pad_col,
            width.max(pad_col + 1),
            ACTION_NOTICE_ROW,
            notice.key.clone(),
            TuiHoverBand::FullLine,
        ));

        if open {
            let body_text = match label.as_ref() {
                Some(lbl) => {
                    notice_body_text(DELEGATE_NOTICE_TYPE, &notice.entry, &notice.fallback, lbl)
                }
                None => notice_text(&notice.entry, &notice.fallback),
            };
            let rendered = host.render_markdown(
                body_text.trim(),
                MarkdownOpts {
                    width: Some(room),
                    padding_x: 0,
                    padding_y: 0,
                    code_block_indent: env.code_block_indent,
                    default_style: Some(theme.fg(ThemeToken::CustomMessageText)),
                    hyperlinks: false,
                    streaming: false,
                    allow_mermaid: false,
                    show_images: false,
                    chip_prefix: None,
                    run_middleware: false,
                },
            );
            let body_start = lines.len();
            let (trimmed_body, leading_blank) = trim_blank_line_edges_with_offset(rendered.lines);
            let body_len = trimmed_body.len();
            let col_offset = prefix_w + 4;
            if let Some(att) = host.transform_attachments(
                rendered.host_attachments,
                AttachmentTransform {
                    skip_rows: leading_blank,
                    max_rows: Some(body_len),
                    max_cols: Some(width.saturating_sub(col_offset)),
                    row_offset: body_start,
                    col_offset,
                },
            ) {
                attachment_parts.push(att);
            }
            for body_line in trimmed_body {
                let mut row = Vec::with_capacity(body_line.spans.len() + 1);
                row.push(Span::raw(format!("{row_prefix}    ")));
                row.extend(body_line.spans);
                lines.push(Line::from(clip_spans_to_width(row, width, ascii)));
            }
        }
    }

    (lines, spots, host.merge_attachments(attachment_parts))
}

// ─────────────────────────────────────────────────────────────────────────────
// TidyTranscriptMiddleware — owns the full tidy transcript layout & events
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct TidyBlockRenderCache {
    epoch_hash: u64,
    blocks: HashMap<u64, Option<RenderedBlock>>,
}

const MAX_TIDY_RENDER_CACHE_ENTRIES: usize = 2_048;

pub(crate) struct TidyTranscriptMiddleware {
    ui_state: Arc<TidyUiState>,
    render_cache: std::sync::RwLock<TidyBlockRenderCache>,
}

impl TidyTranscriptMiddleware {
    pub(crate) fn new(ui_state: Arc<TidyUiState>) -> Self {
        Self {
            ui_state,
            render_cache: std::sync::RwLock::new(TidyBlockRenderCache::default()),
        }
    }

    fn compute_cache_epoch(
        &self,
        cfg: &TidyConfig,
        env: &TuiLayoutEnv<'_>,
        host: &dyn TuiHost,
        copied_chip_id: Option<&str>,
    ) -> u64 {
        let theme = host.theme();
        let mut h = DefaultHasher::new();
        self.ui_state.config_revision().hash(&mut h);
        env.width.hash(&mut h);
        env.pad.hash(&mut h);
        env.tools_expanded.hash(&mut h);
        env.hide_thinking.hash(&mut h);
        std::mem::discriminant(&env.density).hash(&mut h);
        std::mem::discriminant(&env.icon_set).hash(&mut h);
        env.expand_hint.hash(&mut h);
        env.code_block_indent.hash(&mut h);
        env.hyperlinks.hash(&mut h);
        env.show_images.hash(&mut h);
        env.cwd.hash(&mut h);
        env.active_provider.hash(&mut h);
        env.active_model.hash(&mut h);
        copied_chip_id.hash(&mut h);
        if cfg.user_message_time || !cfg.message_time_format.is_empty() {
            (env.now_ms / 60_000).hash(&mut h);
        }
        theme.appearance().hash(&mut h);
        theme.ascii_only().hash(&mut h);
        theme.quantize_256().hash(&mut h);
        for token in [
            ThemeToken::Text,
            ThemeToken::Accent,
            ThemeToken::Border,
            ThemeToken::BorderMuted,
            ThemeToken::Muted,
            ThemeToken::Dim,
            ThemeToken::UserMessageText,
            ThemeToken::MdHeading,
            ThemeToken::MdCodeBlock,
            ThemeToken::SyntaxKeyword,
            ThemeToken::ToolDiffAdded,
            ThemeToken::ToolDiffRemoved,
        ] {
            theme.fg_color(token).hash(&mut h);
        }
        theme.bg(ThemeBgToken::SelectedBg).hash(&mut h);
        theme.bg(ThemeBgToken::UserMessageBg).hash(&mut h);
        h.finish()
    }

    fn sync_cache_epoch(&self, epoch_hash: u64) {
        if let Ok(guard) = self.render_cache.read()
            && guard.epoch_hash == epoch_hash
            && guard.blocks.len() < MAX_TIDY_RENDER_CACHE_ENTRIES
        {
            return;
        }
        if let Ok(mut guard) = self.render_cache.write()
            && (guard.epoch_hash != epoch_hash
                || guard.blocks.len() >= MAX_TIDY_RENDER_CACHE_ENTRIES)
        {
            guard.epoch_hash = epoch_hash;
            guard.blocks.clear();
        }
    }

    fn cache_lookup(&self, epoch_hash: u64, block_key: u64) -> Option<Option<RenderedBlock>> {
        let guard = self.render_cache.read().ok()?;
        if guard.epoch_hash != epoch_hash {
            return None;
        }
        guard.blocks.get(&block_key).cloned()
    }

    fn cache_store(&self, epoch_hash: u64, block_key: u64, value: &Option<RenderedBlock>) {
        if let Ok(mut guard) = self.render_cache.write()
            && guard.epoch_hash == epoch_hash
        {
            if guard.blocks.len() >= MAX_TIDY_RENDER_CACHE_ENTRIES {
                guard.blocks.clear();
            }
            guard.blocks.insert(block_key, value.clone());
        }
    }

    fn item_cache_key(
        &self,
        entries: &[TranscriptEntry],
        index: usize,
        width: usize,
    ) -> Option<u64> {
        let entry = entries.get(index)?;
        let mut h = DefaultHasher::new();
        1u8.hash(&mut h);
        index.hash(&mut h);
        width.hash(&mut h);
        entry.meta.hash(&mut h);
        match &entry.kind {
            TranscriptEntryKind::User { text } => {
                1u8.hash(&mut h);
                text.hash(&mut h);
            }
            TranscriptEntryKind::SkillInvocation { name, content } => {
                2u8.hash(&mut h);
                name.hash(&mut h);
                content.hash(&mut h);
                if entry.meta.skill_has_trailing_user
                    && let Some(TranscriptEntry {
                        kind: TranscriptEntryKind::User { text },
                        ..
                    }) = entries.get(index + 1)
                {
                    text.hash(&mut h);
                }
            }
            TranscriptEntryKind::Shell {
                command,
                output,
                excluded_from_context,
                state,
            } => {
                if matches!(state, pi_plugin::ratatui::TranscriptShellState::Running) {
                    return None;
                }
                3u8.hash(&mut h);
                command.hash(&mut h);
                output.hash(&mut h);
                excluded_from_context.hash(&mut h);
                match state {
                    pi_plugin::ratatui::TranscriptShellState::Running => unreachable!(),
                    pi_plugin::ratatui::TranscriptShellState::Finished {
                        exit_code,
                        cancelled,
                        timed_out,
                        truncated,
                    } => {
                        1u8.hash(&mut h);
                        exit_code.hash(&mut h);
                        cancelled.hash(&mut h);
                        timed_out.hash(&mut h);
                        truncated.hash(&mut h);
                    }
                    pi_plugin::ratatui::TranscriptShellState::Failed(msg) => {
                        2u8.hash(&mut h);
                        msg.hash(&mut h);
                    }
                }
            }
            TranscriptEntryKind::CompactionSummary {
                tokens_before,
                summary,
            } => {
                4u8.hash(&mut h);
                tokens_before.hash(&mut h);
                summary.hash(&mut h);
            }
            TranscriptEntryKind::BranchSummary { summary } => {
                5u8.hash(&mut h);
                summary.hash(&mut h);
            }
            TranscriptEntryKind::Assistant {
                text,
                thinking,
                segments,
                streaming,
                error,
            } => {
                if *streaming {
                    return None;
                }
                6u8.hash(&mut h);
                text.hash(&mut h);
                thinking.hash(&mut h);
                error.hash(&mut h);
                segments.len().hash(&mut h);
                let mut thought_idx = 0usize;
                for seg in segments {
                    match seg {
                        TranscriptAssistantSegment::Thinking(t) => {
                            0u8.hash(&mut h);
                            t.hash(&mut h);
                            if !t.trim().is_empty() {
                                self.ui_state
                                    .thought_expanded(index, thought_idx)
                                    .hash(&mut h);
                                thought_idx += 1;
                            }
                        }
                        TranscriptAssistantSegment::Text(t) => {
                            1u8.hash(&mut h);
                            t.hash(&mut h);
                        }
                    }
                }
                if segments.is_empty() && !thinking.trim().is_empty() {
                    self.ui_state.thought_expanded(index, 0).hash(&mut h);
                }
            }
            _ => return None,
        }
        Some(h.finish())
    }

    #[allow(clippy::too_many_arguments)]
    fn render_tidy_item_cached(
        &self,
        cache_epoch: Option<u64>,
        cfg: &TidyConfig,
        entries: &[TranscriptEntry],
        index: usize,
        width: usize,
        env: &TuiLayoutEnv<'_>,
        host: &dyn TuiHost,
    ) -> Option<RenderedBlock> {
        if let Some(epoch) = cache_epoch
            && let Some(block_key) = self.item_cache_key(entries, index, width)
        {
            if let Some(hit) = self.cache_lookup(epoch, block_key) {
                return hit;
            }
            let rendered = self.render_tidy_item(cfg, entries, index, width, env, host);
            self.cache_store(epoch, block_key, &rendered);
            return rendered;
        }
        self.render_tidy_item(cfg, entries, index, width, env, host)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_final_reply_cached(
        &self,
        cache_epoch: Option<u64>,
        cfg: &TidyConfig,
        entries: &[TranscriptEntry],
        index: usize,
        turn: &DerivedTurn,
        rail_open: bool,
        width: usize,
        env: &TuiLayoutEnv<'_>,
        host: &dyn TuiHost,
    ) -> Option<RenderedBlock> {
        if let Some(epoch) = cache_epoch
            && turn.outcome != TurnOutcome::Running
            && let Some(entry) = entries.get(index)
            && let TranscriptEntryKind::Assistant {
                text,
                segments,
                streaming: false,
                error,
                ..
            } = &entry.kind
        {
            let mut h = DefaultHasher::new();
            2u8.hash(&mut h);
            index.hash(&mut h);
            width.hash(&mut h);
            rail_open.hash(&mut h);
            entry.meta.hash(&mut h);
            text.hash(&mut h);
            error.hash(&mut h);
            segments.len().hash(&mut h);
            for seg in segments {
                match seg {
                    TranscriptAssistantSegment::Thinking(_) => 0u8.hash(&mut h),
                    TranscriptAssistantSegment::Text(t) => {
                        1u8.hash(&mut h);
                        t.hash(&mut h);
                    }
                }
            }
            turn.llm_metrics.ttft_ms.map(f64::to_bits).hash(&mut h);
            turn.llm_metrics.tps.map(f64::to_bits).hash(&mut h);
            let block_key = h.finish();
            if let Some(hit) = self.cache_lookup(epoch, block_key) {
                return hit;
            }
            let rendered = render_final_reply_block(
                &self.ui_state,
                cfg,
                entries,
                index,
                turn,
                rail_open,
                width,
                env,
                host,
            );
            self.cache_store(epoch, block_key, &rendered);
            return rendered;
        }
        render_final_reply_block(
            &self.ui_state,
            cfg,
            entries,
            index,
            turn,
            rail_open,
            width,
            env,
            host,
        )
    }

    fn render_tidy_assistant_entry(
        &self,
        cfg: &TidyConfig,
        entries: &[TranscriptEntry],
        index: usize,
        width: usize,
        env: &TuiLayoutEnv<'_>,
        host: &dyn TuiHost,
    ) -> Option<RenderedBlock> {
        let entry = entries.get(index)?;
        let TranscriptEntryKind::Assistant {
            text,
            thinking,
            segments,
            streaming,
            error,
        } = &entry.kind
        else {
            return None;
        };
        if text.is_empty()
            && thinking.is_empty()
            && segments.is_empty()
            && *streaming
            && error.is_none()
        {
            return host.render_entry_default(index, width);
        }
        let fallback_segments;
        let ordered: &[TranscriptAssistantSegment] = if !segments.is_empty() {
            segments
        } else {
            let mut built = Vec::new();
            if !thinking.trim().is_empty() {
                built.push(TranscriptAssistantSegment::Thinking(
                    thinking.trim().to_string(),
                ));
            }
            if !text.trim().is_empty() {
                built.push(TranscriptAssistantSegment::Text(text.trim().to_string()));
            }
            fallback_segments = built;
            &fallback_segments
        };

        let theme = host.theme();
        let pad = env.pad;
        let chip_prefix = format!("msg:{index}");
        let hovered_chip = hovered_copy_chip_id(env.hovered_spot.as_ref());
        let copied_chip = self
            .ui_state
            .active_copied_chip(Instant::now())
            .map(|(id, _)| id);

        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut spots: Vec<TuiSpot> = Vec::new();
        let mut attachment_parts: Vec<Arc<dyn Any + Send + Sync>> = Vec::new();
        let mut thought_seg_idx = 0usize;

        for segment in ordered {
            match segment {
                TranscriptAssistantSegment::Thinking(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let seg_idx = thought_seg_idx;
                    thought_seg_idx += 1;
                    let offset = lines.len();
                    let (t_lines, t_spots, t_attachments) = render_standalone_thinking_segment(
                        &self.ui_state,
                        cfg,
                        entries,
                        index,
                        seg_idx,
                        trimmed,
                        *streaming,
                        width,
                        env,
                        host,
                    );
                    if let Some(att) = host.transform_attachments(
                        t_attachments,
                        AttachmentTransform {
                            row_offset: offset,
                            ..AttachmentTransform::default()
                        },
                    ) {
                        attachment_parts.push(att);
                    }
                    for mut spot in t_spots {
                        spot.line += offset;
                        spots.push(spot);
                    }
                    lines.extend(t_lines);
                }
                TranscriptAssistantSegment::Text(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if !lines.is_empty() {
                        lines.push(Line::default());
                    }
                    let offset = lines.len();
                    let rendered = host.render_markdown(
                        trimmed,
                        MarkdownOpts {
                            width: Some(width),
                            padding_x: pad,
                            padding_y: 0,
                            code_block_indent: env.code_block_indent,
                            default_style: None,
                            hyperlinks: env.hyperlinks,
                            streaming: *streaming,
                            allow_mermaid: true,
                            show_images: env.show_images,
                            chip_prefix: Some(&chip_prefix),
                            run_middleware: true,
                        },
                    );
                    if let Some(att) = host.transform_attachments(
                        rendered.host_attachments,
                        AttachmentTransform {
                            row_offset: offset,
                            ..AttachmentTransform::default()
                        },
                    ) {
                        attachment_parts.push(att);
                    }
                    let mut seg_lines = rendered.lines;
                    for spot in rendered.spots {
                        if spot.action_id == ACTION_QUOTE_CHIP {
                            if let Some((q_chip_id, q_text)) =
                                decode_copy_chip_payload(&spot.payload)
                            {
                                let is_copied = copied_chip.as_deref() == Some(q_chip_id.as_str());
                                let is_hovered =
                                    hovered_chip.as_deref() == Some(q_chip_id.as_str());
                                let glyph = if is_copied { COPIED_CHIP } else { COPY_CHIP };
                                let chip_style = if is_copied {
                                    theme.fg(ThemeToken::Success)
                                } else if is_hovered {
                                    let mut st =
                                        theme.fg(ThemeToken::Accent).add_modifier(Modifier::BOLD);
                                    if let Some(bg) = theme.bg(ThemeBgToken::SelectedBg) {
                                        st = st.bg(bg);
                                    }
                                    st
                                } else {
                                    theme.fg(ThemeToken::Muted)
                                };
                                if let Some(line) = seg_lines.get_mut(spot.line)
                                    && splice_padded_quote_chip(line, pad, glyph, chip_style)
                                {
                                    spots.push(make_copy_chip_spot(
                                        offset + spot.line,
                                        pad - 1,
                                        pad,
                                        &q_chip_id,
                                        &q_text,
                                    ));
                                }
                            }
                        } else {
                            let mut shifted = spot;
                            shifted.line += offset;
                            spots.push(shifted);
                        }
                    }
                    lines.extend(seg_lines);
                }
            }
        }

        if let Some(err) = error.as_deref().filter(|e| !e.trim().is_empty()) {
            if !lines.is_empty() {
                lines.push(Line::default());
            }
            let inner_w = width.saturating_sub(pad.saturating_mul(2)).max(1);
            let pad_str = " ".repeat(pad);
            for mut err_line in wrap_plain_lines(err, theme.fg(ThemeToken::Error), inner_w) {
                if pad > 0 {
                    err_line.spans.insert(0, Span::raw(pad_str.clone()));
                }
                lines.push(err_line);
            }
        }

        if lines.is_empty() {
            return None;
        }
        Some(RenderedBlock {
            transcript_index: Some(index),
            extension_index: None,
            group_key: None,
            lines: Arc::new(lines),
            spots: Arc::new(spots),
            background_spans: Arc::new(Vec::new()),
            is_prompt_boundary: true,
            working: false,
            gap_before: None,
            host_attachments: host.merge_attachments(attachment_parts),
        })
    }

    fn render_tidy_item(
        &self,
        cfg: &TidyConfig,
        entries: &[TranscriptEntry],
        index: usize,
        width: usize,
        env: &TuiLayoutEnv<'_>,
        host: &dyn TuiHost,
    ) -> Option<RenderedBlock> {
        let entry = entries.get(index)?;
        match &entry.kind {
            TranscriptEntryKind::User { text } => {
                if let Some(view) = render_tidy_user_message(
                    &self.ui_state,
                    cfg,
                    index,
                    text,
                    text,
                    entry.meta.timestamp_ms,
                    width,
                    env,
                    host,
                ) {
                    let mut block = RenderedBlock::from_view(Some(index), view);
                    block.is_prompt_boundary = true;
                    return Some(block);
                }
                host.render_entry_default(index, width)
            }
            TranscriptEntryKind::SkillInvocation { name, content } => {
                let paired_user = entry
                    .meta
                    .skill_has_trailing_user
                    .then(|| entries.get(index + 1))
                    .flatten()
                    .and_then(|next| match &next.kind {
                        TranscriptEntryKind::User { text } => Some(text.as_str()),
                        _ => None,
                    });
                let view = render_tidy_skill_invocation(
                    &self.ui_state,
                    cfg,
                    index,
                    name,
                    content,
                    paired_user,
                    entry.meta.expanded,
                    entry.meta.timestamp_ms,
                    width,
                    env,
                    host,
                );
                let mut block = RenderedBlock::from_view(Some(index), view);
                block.is_prompt_boundary = true;
                Some(block)
            }
            TranscriptEntryKind::Shell {
                command,
                output,
                excluded_from_context,
                state,
            } if width >= 6 => {
                let view = render_tidy_shell_card(
                    cfg,
                    command,
                    output,
                    *excluded_from_context,
                    state,
                    entry.meta.expanded,
                    width,
                    env,
                    host,
                );
                Some(RenderedBlock::from_view(Some(index), view))
            }
            TranscriptEntryKind::CompactionSummary {
                tokens_before,
                summary,
            } if cfg.frame_messages => {
                let formatted = format_with_commas(*tokens_before);
                let view = render_tidy_summary_card(
                    cfg,
                    "compaction",
                    &format!("Compacted from {formatted} tokens"),
                    &format!("**Compacted from {formatted} tokens**\n\n{summary}"),
                    entry.meta.expanded,
                    width,
                    env,
                    host,
                );
                Some(RenderedBlock::from_view(Some(index), view))
            }
            TranscriptEntryKind::BranchSummary { summary } if cfg.frame_messages => {
                let view = render_tidy_summary_card(
                    cfg,
                    "branch",
                    "Branch summary",
                    &format!("**Branch Summary**\n\n{summary}"),
                    entry.meta.expanded,
                    width,
                    env,
                    host,
                );
                Some(RenderedBlock::from_view(Some(index), view))
            }
            TranscriptEntryKind::Assistant { .. } => {
                self.render_tidy_assistant_entry(cfg, entries, index, width, env, host)
            }
            _ => host.render_entry_default(index, width),
        }
    }
}

fn format_with_commas(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn dedupe_error_text(entry: &TranscriptEntry) -> Option<String> {
    match &entry.kind {
        TranscriptEntryKind::Notice { text } => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            let is_err = entry.meta.is_error
                || trimmed.starts_with("Error:")
                || trimmed.starts_with("Retry failed after ");
            is_err.then(|| trimmed.to_string())
        }
        TranscriptEntryKind::Assistant {
            text,
            thinking,
            streaming: false,
            error: Some(err),
            ..
        } => {
            if !text.trim().is_empty() || !thinking.trim().is_empty() {
                return None;
            }
            if entry.meta.has_tool_calls || entry.meta.stop_reason.as_deref() == Some("aborted") {
                return None;
            }
            let trimmed = err.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        _ => None,
    }
}

impl TranscriptMiddleware for TidyTranscriptMiddleware {
    fn state_revision(&self) -> u64 {
        self.ui_state.revision()
    }

    fn item_dynamic_stamp(
        &self,
        entries: &[TranscriptEntry],
        index: usize,
        env: &TuiLayoutEnv<'_>,
    ) -> Option<u64> {
        let (enabled, user_message_time) = self.ui_state.stamp_flags();
        if !enabled {
            return None;
        }
        let entry = entries.get(index)?;
        let mut hasher = DefaultHasher::new();
        match &entry.kind {
            TranscriptEntryKind::User { .. } | TranscriptEntryKind::SkillInvocation { .. } => {
                if user_message_time {
                    (env.now_ms / 60_000).hash(&mut hasher);
                }
                if matches!(entry.kind, TranscriptEntryKind::SkillInvocation { .. })
                    && let Some(TranscriptEntry {
                        kind: TranscriptEntryKind::User { text },
                        ..
                    }) = entries.get(index + 1)
                {
                    text.hash(&mut hasher);
                }
                Some(hasher.finish().max(1))
            }
            TranscriptEntryKind::Assistant {
                streaming: true, ..
            } => {
                if let Ok(rt) = self.ui_state.runtime.read()
                    && let Some(&(chars, at)) = rt.thought_growth.get(&index)
                {
                    chars.hash(&mut hasher);
                    ((at.elapsed().as_millis() as u64) / THOUGHT_TICK_MS).hash(&mut hasher);
                    env.animation_frame.hash(&mut hasher);
                }
                Some(hasher.finish().max(1))
            }
            _ => None,
        }
    }

    fn layout(
        &self,
        entries: &[TranscriptEntry],
        env: &TuiLayoutEnv<'_>,
        host: &dyn TuiHost,
        next: NextTranscriptLayout<'_>,
    ) -> TranscriptLayout {
        let cfg = self.ui_state.config();
        if !cfg.enabled {
            return next(entries, env, host);
        }

        let now = Instant::now();
        let mut next_repaint_ms: Option<u64> = None;
        let mut note_repaint = |ms: u64| {
            let clamped = ms.max(16);
            next_repaint_ms = Some(next_repaint_ms.map_or(clamped, |cur| cur.min(clamped)));
        };

        let copied_chip_id = self.ui_state.active_copied_chip(now).map(|(id, rem_ms)| {
            note_repaint(rem_ms);
            id
        });
        let cache_epoch = env.hovered_spot.is_none().then(|| {
            let epoch = self.compute_cache_epoch(&cfg, env, host, copied_chip_id.as_deref());
            self.sync_cache_epoch(epoch);
            epoch
        });

        // Update live thinking growth timestamps for streaming assistant entries.
        if let Ok(mut rt) = self.ui_state.runtime.write() {
            for entry in entries {
                if let TranscriptEntryKind::Assistant {
                    thinking,
                    segments,
                    streaming: true,
                    ..
                } = &entry.kind
                {
                    let len = if segments.is_empty() {
                        thinking.len()
                    } else {
                        segments
                            .iter()
                            .map(|s| match s {
                                TranscriptAssistantSegment::Thinking(t) => t.len(),
                                TranscriptAssistantSegment::Text(_) => 0,
                            })
                            .sum()
                    };
                    if len > 0 {
                        let grew = rt
                            .thought_growth
                            .get(&entry.index)
                            .is_none_or(|&(prev, _)| len > prev);
                        if grew {
                            rt.thought_growth.insert(entry.index, (len, now));
                        }
                    }
                }
            }
        }

        let derived = {
            let rt = self.ui_state.runtime.read().ok();
            let empty_store = TurnStore::default();
            let store_ref = rt.as_ref().map_or(&empty_store, |r| &r.turn_store);
            derive_turns(store_ref, &cfg, entries, env)
        };

        // Snapshot collapsible turn ordinals for `/tidy turn [N|last]`.
        if let Ok(mut rt) = self.ui_state.runtime.write() {
            rt.last_turns = derived
                .turns
                .iter()
                .filter(|t| t.has_process && t.ordinal > 0)
                .map(|t| {
                    let folded = is_turn_folded(&rt.turn_store, &cfg, t);
                    (t.ordinal, t.key.clone(), folded)
                })
                .collect();
        }

        let theme = host.theme();
        let width = env.width.max(1);
        let pad = env.pad;
        let ascii = env.icon_set == PresentationIconSet::Ascii || theme.ascii_only();
        let fold_groups = cfg.group_tools;
        let collapse_turns_on = cfg.collapse_turns != TidyCollapseTurns::Off;
        let dedupe_errors = cfg.dedupe_errors;
        let anchored_by_tool = &derived.anchored_by_tool;

        let mut blocks: Vec<RenderedBlock> = Vec::with_capacity(entries.len());
        let mut rendered_turns: HashSet<usize> = HashSet::new();
        let mut prev_was_open_group = false;
        let mut i = 0usize;

        while i < entries.len() {
            // Unified /skill:<name> prompt adopted its immediately following User(msg).
            if i > 0
                && matches!(entries[i].kind, TranscriptEntryKind::User { .. })
                && matches!(
                    entries[i - 1].kind,
                    TranscriptEntryKind::SkillInvocation { .. }
                )
                && entries[i - 1].meta.skill_has_trailing_user
            {
                i += 1;
                continue;
            }

            if is_hidden_job_notification(&cfg, &entries[i]) {
                i += 1;
                continue;
            }

            if derived.claimed_notice_indices.contains(&i) {
                i += 1;
                continue;
            }

            // Whole-turn folding & final reply framing.
            if let Some(&turn_slot) = derived.turn_by_item.get(&i) {
                let turn = &derived.turns[turn_slot];
                if collapse_turns_on && turn.has_process {
                    if !rendered_turns.insert(turn_slot) {
                        i += 1;
                        continue;
                    }
                    let folded = self
                        .ui_state
                        .runtime
                        .read()
                        .ok()
                        .is_some_and(|rt| is_turn_folded(&rt.turn_store, &cfg, turn));
                    let mut summary_block =
                        render_turn_summary_block(&cfg, entries, turn, folded, width, env, host);
                    summary_block.gap_before =
                        Some(if turn.root_index.is_none() && !blocks.is_empty() {
                            GAP_RUN
                        } else {
                            GAP_PART
                        });
                    blocks.push(summary_block);

                    if folded {
                        let visible_idx = if turn.outcome == TurnOutcome::Running {
                            turn.latest_text_index
                        } else {
                            turn.final_reply_index
                                .or_else(|| failed_last_index(entries, turn))
                        };
                        if let Some(vidx) = visible_idx {
                            if Some(vidx) == turn.final_reply_index
                                && let Some(mut reply_block) = self.render_final_reply_cached(
                                    cache_epoch,
                                    &cfg,
                                    entries,
                                    vidx,
                                    turn,
                                    false,
                                    width,
                                    env,
                                    host,
                                )
                            {
                                reply_block.gap_before = Some(0);
                                blocks.push(reply_block);
                            } else if let Some(mut block) = self.render_tidy_item_cached(
                                cache_epoch,
                                &cfg,
                                entries,
                                vidx,
                                width,
                                env,
                                host,
                            ) {
                                block.gap_before = Some(0);
                                blocks.push(block);
                            }
                        }
                    } else {
                        let rail_style = theme.resolve_color_or(
                            &cfg.message_border_colors.assistant,
                            ThemeToken::Border,
                        );
                        let rail_width = width.saturating_sub(1).max(4);
                        let final_idx = (turn.outcome != TurnOutcome::Running)
                            .then_some(turn.final_reply_index)
                            .flatten();
                        let process_indices: Vec<usize> = turn
                            .item_indices
                            .iter()
                            .copied()
                            .filter(|&idx| {
                                Some(idx) != final_idx
                                    && !derived.claimed_notice_indices.contains(&idx)
                                    && !is_hidden_job_notification(&cfg, &entries[idx])
                            })
                            .collect();

                        let mut step_emitted = false;
                        let mut turn_prev_open_group = false;
                        let mut p = 0usize;
                        while p < process_indices.len() {
                            let idx = process_indices[p];
                            if fold_groups {
                                let (group, next_global) = collect_tool_group(&cfg, entries, idx);
                                if let Some(mut group) = group {
                                    if let Some(fidx) = final_idx {
                                        group.entries.retain(|e| match e {
                                            GroupEntry::Carrier { index, .. }
                                            | GroupEntry::Tool { index } => *index < fidx,
                                        });
                                        group.tool_indices.retain(|&ti| ti < fidx);
                                        group.member_indices.retain(|&mi| mi < fidx);
                                    }
                                    if !group.tool_indices.is_empty() {
                                        let is_open =
                                            self.ui_state.group_is_open(&group.key, cfg.group_open);
                                        let (group_block, delay) = render_tool_group_block(
                                            &self.ui_state,
                                            &cfg,
                                            entries,
                                            &group,
                                            anchored_by_tool,
                                            rail_width,
                                            env,
                                            host,
                                        );
                                        if let Some(ms) = delay {
                                            note_repaint(ms);
                                        }
                                        if step_emitted && !turn_prev_open_group {
                                            blocks.push(open_turn_rail_spacer(
                                                pad, rail_style, ascii,
                                            ));
                                        }
                                        blocks.push(apply_open_turn_rail(
                                            &group_block,
                                            pad,
                                            rail_style,
                                            ascii,
                                            host,
                                        ));
                                        step_emitted = true;
                                        turn_prev_open_group = is_open;
                                        while p < process_indices.len()
                                            && process_indices[p] < next_global
                                        {
                                            p += 1;
                                        }
                                        continue;
                                    }
                                }
                            }

                            if let Some(mut step_block) = self.render_tidy_item_cached(
                                cache_epoch,
                                &cfg,
                                entries,
                                idx,
                                rail_width,
                                env,
                                host,
                            ) {
                                let is_pinned = fold_groups && is_pinned_tool(&cfg, &entries[idx]);
                                let below_open = is_pinned
                                    && process_indices.get(p + 1).is_some_and(|&next_i| {
                                        next_group_is_open(&self.ui_state, &cfg, entries, next_i)
                                    });
                                let above_open = is_pinned && turn_prev_open_group;
                                if above_open || below_open {
                                    let mut lines_vec = (*step_block.lines).clone();
                                    join_box_corners(
                                        &mut lines_vec,
                                        above_open,
                                        below_open,
                                        theme.fg(ThemeToken::BorderMuted),
                                    );
                                    step_block.lines = Arc::new(lines_vec);
                                }
                                if step_emitted && !above_open {
                                    blocks.push(open_turn_rail_spacer(pad, rail_style, ascii));
                                }
                                blocks.push(apply_open_turn_rail(
                                    &step_block,
                                    pad,
                                    rail_style,
                                    ascii,
                                    host,
                                ));
                                step_emitted = true;
                                turn_prev_open_group = below_open;

                                if let TranscriptEntryKind::Tool { id, .. } = &entries[idx].kind
                                    && let Some(notices) = anchored_by_tool.get(id.as_str())
                                {
                                    let prefix = format!("{}  ", " ".repeat(pad));
                                    let (n_lines, n_spots, n_attachments) =
                                        render_anchored_notice_rows(
                                            &self.ui_state,
                                            &cfg,
                                            notices,
                                            false,
                                            &prefix,
                                            pad,
                                            rail_width,
                                            env,
                                            host,
                                        );
                                    if !n_lines.is_empty() {
                                        let n_block = RenderedBlock::from_view(
                                            Some(idx),
                                            RenderedView {
                                                lines: n_lines,
                                                spots: n_spots,
                                                background_spans: Vec::new(),
                                                host_attachments: n_attachments,
                                            },
                                        );
                                        blocks.push(apply_open_turn_rail(
                                            &n_block, pad, rail_style, ascii, host,
                                        ));
                                    }
                                }
                            }
                            p += 1;
                        }

                        if let Some(fidx) = final_idx {
                            if step_emitted {
                                blocks.push(open_turn_rail_spacer(pad, rail_style, ascii));
                            }
                            if let Some(mut reply_block) = self.render_final_reply_cached(
                                cache_epoch,
                                &cfg,
                                entries,
                                fidx,
                                turn,
                                true,
                                width,
                                env,
                                host,
                            ) {
                                reply_block.gap_before = Some(0);
                                blocks.push(reply_block);
                            } else if let Some(mut block) = self.render_tidy_item_cached(
                                cache_epoch,
                                &cfg,
                                entries,
                                fidx,
                                width,
                                env,
                                host,
                            ) {
                                block.gap_before = Some(0);
                                blocks.push(block);
                            }
                        }
                    }
                    prev_was_open_group = false;
                    i += 1;
                    continue;
                }

                if Some(i) == turn.final_reply_index
                    && let Some(mut reply_block) = self.render_final_reply_cached(
                        cache_epoch,
                        &cfg,
                        entries,
                        i,
                        turn,
                        false,
                        width,
                        env,
                        host,
                    )
                {
                    reply_block.gap_before = Some(GAP_PART);
                    blocks.push(reply_block);
                    prev_was_open_group = false;
                    i += 1;
                    continue;
                }
            }

            // Deduplicate consecutive identical error rows.
            if dedupe_errors && let Some(first_err) = dedupe_error_text(&entries[i]) {
                let mut j = i + 1;
                let mut count = 1usize;
                let mut display_err = first_err;
                while j < entries.len() {
                    if let Some(next_err) = dedupe_error_text(&entries[j]) {
                        if next_err == display_err {
                            count += 1;
                            j += 1;
                            continue;
                        }
                        if next_err.starts_with("Retry failed after ")
                            && next_err.contains(display_err.trim_start_matches("Error: "))
                        {
                            display_err = next_err;
                            count = 1;
                            j += 1;
                            continue;
                        }
                    }
                    break;
                }
                let view = render_tidy_error_card(&cfg, &display_err, count, width, env, host);
                let mut err_block = RenderedBlock::from_view(Some(i), view);
                err_block.gap_before = Some(GAP_PART);
                blocks.push(err_block);
                prev_was_open_group = false;
                i = j;
                continue;
            }

            // 3-level tidy tool & carrier-thinking groups.
            if fold_groups {
                let (group, next_idx) = collect_tool_group(&cfg, entries, i);
                if let Some(group) = group {
                    let is_open = self.ui_state.group_is_open(&group.key, cfg.group_open);
                    let (mut group_block, delay) = render_tool_group_block(
                        &self.ui_state,
                        &cfg,
                        entries,
                        &group,
                        anchored_by_tool,
                        width,
                        env,
                        host,
                    );
                    if let Some(ms) = delay {
                        note_repaint(ms);
                    }
                    group_block.gap_before = Some(if prev_was_open_group { 0 } else { GAP_PART });
                    blocks.push(group_block);
                    prev_was_open_group = is_open;
                    i = next_idx;
                    continue;
                }
            }

            if let Some(mut block) =
                self.render_tidy_item_cached(cache_epoch, &cfg, entries, i, width, env, host)
            {
                let is_run_start = matches!(
                    entries[i].kind,
                    TranscriptEntryKind::User { .. } | TranscriptEntryKind::SkillInvocation { .. }
                );
                let is_pinned = fold_groups && is_pinned_tool(&cfg, &entries[i]);
                let below_open =
                    is_pinned && next_group_is_open(&self.ui_state, &cfg, entries, i + 1);
                let above_open = is_pinned && prev_was_open_group;
                let gap = if above_open {
                    0
                } else if is_run_start && !blocks.is_empty() {
                    GAP_RUN
                } else {
                    GAP_PART
                };
                if above_open || below_open {
                    let mut lines_vec = (*block.lines).clone();
                    join_box_corners(
                        &mut lines_vec,
                        above_open,
                        below_open,
                        theme.fg(ThemeToken::BorderMuted),
                    );
                    block.lines = Arc::new(lines_vec);
                }
                block.gap_before = Some(gap);
                blocks.push(block);
                prev_was_open_group = below_open;
            } else {
                prev_was_open_group = false;
            }
            i += 1;
        }

        TranscriptLayout {
            blocks,
            next_repaint_in_ms: next_repaint_ms,
        }
    }

    fn on_spot_event(
        &self,
        spot: &TuiSpot,
        event: TuiSpotEvent,
        entries: &[TranscriptEntry],
        env: &TuiLayoutEnv<'_>,
    ) -> TuiEffect {
        let TuiSpotEvent::Click = event;
        let cfg = self.ui_state.config();
        match spot.action_id.as_str() {
            ACTION_COPY_CHIP => {
                if let Some((chip_id, text)) = decode_copy_chip_payload(&spot.payload) {
                    self.ui_state.set_copied_chip(chip_id);
                    return TuiEffect::CopyToClipboard {
                        text,
                        notice: Some("Copied to clipboard".to_string()),
                    };
                }
                TuiEffect::None
            }
            ACTION_TURN_HEADER => {
                if let Ok(mut rt) = self.ui_state.runtime.write() {
                    let derived = derive_turns(&rt.turn_store, &cfg, entries, env);
                    let currently_folded = derived
                        .turns
                        .iter()
                        .find(|t| t.key == spot.payload)
                        .is_none_or(|t| is_turn_folded(&rt.turn_store, &cfg, t));
                    rt.turn_store.toggle_turn(&spot.payload, currently_folded);
                }
                self.ui_state.bump_revision();
                TuiEffect::Handled
            }
            ACTION_NOTICE_ROW => {
                if let Ok(mut rt) = self.ui_state.runtime.write() {
                    rt.turn_store.toggle_notice(&spot.payload);
                }
                self.ui_state.bump_revision();
                TuiEffect::Handled
            }
            ACTION_GROUP_HEADER => {
                self.ui_state.toggle_group(&spot.payload);
                TuiEffect::Handled
            }
            ACTION_GROUP_TOOL_ROW => {
                if let Some((group_key, idx_str)) = spot.payload.split_once('\n')
                    && let Ok(index) = idx_str.parse::<usize>()
                {
                    self.ui_state.toggle_group_tool(group_key, index);
                    return TuiEffect::Handled;
                }
                TuiEffect::None
            }
            ACTION_GROUP_THOUGHT_ROW => {
                let mut parts = spot.payload.splitn(3, '\n');
                if let (Some(group_key), Some(idx_s), Some(seg_s)) =
                    (parts.next(), parts.next(), parts.next())
                    && let (Ok(idx), Ok(seg)) = (idx_s.parse::<usize>(), seg_s.parse::<usize>())
                {
                    self.ui_state.toggle_thought(group_key, idx, seg);
                    return TuiEffect::Handled;
                }
                TuiEffect::None
            }
            ACTION_NESTED_FOLD_ROW => {
                if let Some((idx_s, section_id)) = spot.payload.split_once('\n')
                    && let Ok(idx) = idx_s.parse::<usize>()
                {
                    self.ui_state.toggle_folded_section(idx, section_id);
                    return TuiEffect::Handled;
                }
                TuiEffect::None
            }
            ACTION_SKILL_TOGGLE => {
                if let Ok(index) = spot.payload.parse::<usize>() {
                    return TuiEffect::ToggleItem {
                        transcript_index: index,
                    };
                }
                TuiEffect::None
            }
            _ => TuiEffect::None,
        }
    }

    fn on_tui_event(&self, event: TuiLifecycleEvent<'_>, now_ms: i64) {
        match event {
            TuiLifecycleEvent::Agent(agent_event) => {
                if let Ok(mut rt) = self.ui_state.runtime.write() {
                    match agent_event {
                        AgentEvent::AgentStart | AgentEvent::TurnStart => {
                            rt.turn_store.begin(now_ms);
                        }
                        AgentEvent::MessageStart {
                            message: Message::Assistant(msg),
                        } => {
                            let key = format!(
                                "assistant:{}:{}:{}",
                                msg.timestamp_ms,
                                msg.provider.as_str(),
                                msg.model.as_str()
                            );
                            rt.turn_store.note_assistant_start(key, now_ms);
                        }
                        AgentEvent::MessageUpdate { update, .. } => {
                            if matches!(
                                update.as_ref(),
                                StreamEvent::TextDelta { .. } | StreamEvent::ThinkingDelta { .. }
                            ) {
                                rt.turn_store.note_first_token(now_ms);
                            }
                        }
                        AgentEvent::MessageEnd {
                            message: Message::Assistant(msg),
                        } => {
                            let key = format!(
                                "assistant:{}:{}:{}",
                                msg.timestamp_ms,
                                msg.provider.as_str(),
                                msg.model.as_str()
                            );
                            let stop_str = match msg.stop_reason {
                                StopReason::Error => Some("error".to_string()),
                                StopReason::Aborted => Some("aborted".to_string()),
                                StopReason::Length => Some("length".to_string()),
                                StopReason::ToolUse => Some("toolUse".to_string()),
                                StopReason::Stop => Some("stop".to_string()),
                                _ => None,
                            };
                            rt.turn_store.note_assistant_end(
                                key,
                                msg.duration_ms.map(|ms| ms as f64),
                                Some(msg.usage.output),
                                stop_str,
                            );
                        }
                        AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                            rt.turn_store.tool_start(tool_call_id.as_str(), now_ms);
                        }
                        AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                            rt.turn_store.tool_end(tool_call_id.as_str(), now_ms);
                        }
                        _ => {}
                    }
                }
            }
            TuiLifecycleEvent::AgentSettled { aborted, entries } => {
                if let Ok(mut rt) = self.ui_state.runtime.write() {
                    rt.turn_store.settle(entries, aborted, now_ms);
                }
                self.ui_state.bump_revision();
            }
            TuiLifecycleEvent::EntryAppended { entry, .. } => {
                if let Ok(mut rt) = self.ui_state.runtime.write() {
                    rt.turn_store.restore_session_entry(entry);
                }
                self.ui_state.bump_revision();
            }
            TuiLifecycleEvent::SessionLoaded {
                session_entries, ..
            } => {
                if let Ok(mut rt) = self.ui_state.runtime.write() {
                    rt.turn_store.clear();
                    for entry in session_entries {
                        rt.turn_store.restore_session_entry(entry);
                    }
                }
                self.ui_state.bump_revision();
            }
            TuiLifecycleEvent::Reset(reason) => match reason {
                TuiResetReason::NewSession | TuiResetReason::Resume | TuiResetReason::Clear => {
                    self.ui_state.reset_view_state(true);
                }
                TuiResetReason::ToolsExpandToggled(expanded) => {
                    self.ui_state.set_tools_expanded(expanded);
                }
            },
        }
    }

    fn drain_effects(&self) -> Vec<TuiEffect> {
        self.ui_state.drain_effects()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_ms_merges_overlapping_intervals() {
        assert_eq!(union_ms(&[]), 0);
        assert_eq!(union_ms(&[(100, 300), (200, 500), (600, 700)]), 500);
        assert_eq!(union_ms(&[(500, 700), (100, 600)]), 600);
    }

    #[test]
    fn format_turn_metrics_formats_ttft_and_tps() {
        assert_eq!(
            format_turn_metrics(TurnLlmMetrics {
                ttft_ms: Some(1_200.0),
                tps: Some(48.54),
            }),
            "TTFT 1.2s · 48.5 tok/s"
        );
        assert_eq!(
            format_turn_metrics(TurnLlmMetrics {
                ttft_ms: Some(420.0),
                tps: Some(125.4),
            }),
            "TTFT 420ms · 125 tok/s"
        );
        assert_eq!(format_turn_metrics(TurnLlmMetrics::default()), "");
    }

    #[test]
    fn saved_turn_roundtrips_camel_case_wire_format() {
        let saved = SavedTurn {
            keys: vec!["user:1::".into(), "assistant:2:openai:gpt-5".into()],
            started_at: 1_000,
            ended_at: 13_000,
            outcome: TurnOutcome::Completed,
            tool_ms: Some(4_500),
        };
        let json = serde_json::to_value(&saved).unwrap();
        assert_eq!(json["startedAt"], 1_000);
        assert_eq!(json["endedAt"], 13_000);
        assert_eq!(json["outcome"], "completed");
        assert_eq!(json["toolMs"], 4_500);
        let parsed: SavedTurn = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, saved);
    }
}
