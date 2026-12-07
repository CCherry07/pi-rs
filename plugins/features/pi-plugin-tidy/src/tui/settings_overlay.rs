//! Live-preview `/tidy settings` interactive overlay implementing [`TuiOverlay`].
//!
//! Exposes all 29 curated `tidy.*` settings in exact `pi-tidy` order (`settings-popup.ts:134-164`),
//! mutating [`TidyUiState`]'s `TidyConfig` live on `←`/`→`/`Space` so the transcript behind the
//! popup updates immediately, restoring the snapshot on `Esc`/cancel, and returning only modified
//! keys on `Enter`/`Ctrl+S`.

use std::collections::BTreeMap;
use std::sync::Arc;

use pi_plugin::ratatui::buffer::Buffer;
use pi_plugin::ratatui::layout::Rect;
use pi_plugin::ratatui::style::Modifier;
use pi_plugin::ratatui::text::{Line, Span};
use pi_plugin::ratatui::widgets::clear::Clear;
use pi_plugin::ratatui::{
    ThemeToken, TuiHost, TuiKeyCode, TuiKeyEvent, TuiOverlay, TuiOverlayUpdate, Widget,
};
use pi_plugin::{PluginSettingsScopeInfo, apply_namespace_patch, merge_settings_values};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::command::{ResolvedTidyScopes, TidySettingsScopeEntry};
use crate::config::{
    TidyAlign, TidyCollapseTurns, TidyConfig, TidyConfigPatch, TidyHeaderStyle, TidyStyle,
    TidySurfaceStyle,
};

use super::state::TidyUiState;

/// Outcome returned when the user saves changes in [`TidySettingsOverlay`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TidySettingsOutcome {
    pub(crate) target_scope: Option<String>,
    pub(crate) changed_keys: Vec<&'static str>,
    pub(crate) patch: TidyConfigPatch,
    pub(crate) needs_reload: bool,
}

/// All 29 interactive `/tidy settings` rows in exact `pi-tidy` order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TidySettingId {
    CollapseTurns,
    GroupTools,
    Style,
    BashResultLines,
    GroupOpen,
    ToolRowLines,
    WriteLines,
    SplitDiff,
    DiffLines,
    DiffContext,
    FinalReplyStyle,
    UserMessageStyle,
    UserMessageFill,
    UserMessageAlign,
    UserMessageTime,
    MessageHeaderStyle,
    ReplyMetrics,
    Icons,
    HighlightBash,
    CodeBlocks,
    RenderMarkdown,
    RenderLatex,
    HexSwatches,
    FrameMessages,
    DedupeErrors,
    CleanCopy,
    BackgroundJobs,
    HideJobNotifications,
    Enabled,
}

impl TidySettingId {
    pub(crate) const ALL: &'static [Self] = &[
        Self::CollapseTurns,
        Self::GroupTools,
        Self::Style,
        Self::BashResultLines,
        Self::GroupOpen,
        Self::ToolRowLines,
        Self::WriteLines,
        Self::SplitDiff,
        Self::DiffLines,
        Self::DiffContext,
        Self::FinalReplyStyle,
        Self::UserMessageStyle,
        Self::UserMessageFill,
        Self::UserMessageAlign,
        Self::UserMessageTime,
        Self::MessageHeaderStyle,
        Self::ReplyMetrics,
        Self::Icons,
        Self::HighlightBash,
        Self::CodeBlocks,
        Self::RenderMarkdown,
        Self::RenderLatex,
        Self::HexSwatches,
        Self::FrameMessages,
        Self::DedupeErrors,
        Self::CleanCopy,
        Self::BackgroundJobs,
        Self::HideJobNotifications,
        Self::Enabled,
    ];

    pub(crate) const fn id(self) -> &'static str {
        match self {
            Self::CollapseTurns => "collapseTurns",
            Self::GroupTools => "groupTools",
            Self::Style => "style",
            Self::BashResultLines => "bashResultLines",
            Self::GroupOpen => "groupOpen",
            Self::ToolRowLines => "toolRowLines",
            Self::WriteLines => "writeLines",
            Self::SplitDiff => "splitDiff",
            Self::DiffLines => "diffLines",
            Self::DiffContext => "diffContext",
            Self::FinalReplyStyle => "finalReplyStyle",
            Self::UserMessageStyle => "userMessageStyle",
            Self::UserMessageFill => "userMessageFill",
            Self::UserMessageAlign => "userMessageAlign",
            Self::UserMessageTime => "userMessageTime",
            Self::MessageHeaderStyle => "messageHeaderStyle",
            Self::ReplyMetrics => "replyMetrics",
            Self::Icons => "icons",
            Self::HighlightBash => "highlightBash",
            Self::CodeBlocks => "codeBlocks",
            Self::RenderMarkdown => "renderMarkdown",
            Self::RenderLatex => "renderLatex",
            Self::HexSwatches => "hexSwatches",
            Self::FrameMessages => "frameMessages",
            Self::DedupeErrors => "dedupeErrors",
            Self::CleanCopy => "cleanCopy",
            Self::BackgroundJobs => "backgroundJobs",
            Self::HideJobNotifications => "hideJobNotifications",
            Self::Enabled => "enabled",
        }
    }

    pub(crate) const fn description(self) -> &'static str {
        match self {
            Self::CollapseTurns => {
                "Fold a run's process to one summary line (afterRun, live while streaming, or off)"
            }
            Self::GroupTools => "Fold consecutive tool calls within a step into one summary line",
            Self::Style => {
                "How surfaces are edged: rail (top and bottom rules) or frame (rounded box)"
            }
            Self::BashResultLines => {
                "Collapsed bash output preview height in visual lines (0 hides output until expanded)"
            }
            Self::GroupOpen => {
                "Start each new tool group open (one row per call) instead of folded"
            }
            Self::ToolRowLines => "Rows a call in an open tool group may occupy before truncating",
            Self::WriteLines => {
                "Collapsed write file preview height in visual lines (0 keeps header only)"
            }
            Self::SplitDiff => "Render edit diffs and fenced diff blocks as side-by-side panes",
            Self::DiffLines => "Collapsed split-diff body height in rows",
            Self::DiffContext => {
                "Unchanged context lines kept on each side of an edit change (0–4)"
            }
            Self::FinalReplyStyle => {
                "Final assistant reply edge style (follows style when unset, or off for pi's default)"
            }
            Self::UserMessageStyle => {
                "Your message edge style (follows style when unset, or off for pi's default)"
            }
            Self::UserMessageFill => {
                "Extend user message edges across the full width instead of hugging text"
            }
            Self::UserMessageAlign => "Horizontal alignment of framed or railed user messages",
            Self::UserMessageTime => "Show message timestamp next to the user icon",
            Self::MessageHeaderStyle => {
                "Message top edge label layout: inline or split with a rule before time"
            }
            Self::ReplyMetrics => {
                "Show mean TTFT and output tok/s next to the time in the final reply's top edge"
            }
            Self::Icons => "Show Nerd Font icons on boxes, rows, message labels, and copy chips",
            Self::HighlightBash => {
                "Syntax-highlight bash commands and inline shell, Python, or Node payloads"
            }
            Self::CodeBlocks => {
                "Draw fenced code blocks in replies with labelled rules and a copy chip"
            }
            Self::RenderMarkdown => {
                "Render Markdown files in write previews and expanded read results"
            }
            Self::RenderLatex => "Highlight LaTeX files and render bare display-math environments",
            Self::HexSwatches => {
                "Paint a colored dot in front of hex, rgb(), and hsl() colors in messages"
            }
            Self::FrameMessages => {
                "Style compaction, branch, custom extension messages, and ! bash runs"
            }
            Self::DedupeErrors => "Fold repeated retry error rows into one framed row with ×N",
            Self::CleanCopy => "Strip tidy frames and rails when copying fullscreen selections",
            Self::BackgroundJobs => {
                "Show live pi-processes job status on the tool row that started it"
            }
            Self::HideJobNotifications => {
                "Fold background job notification messages into their tool row"
            }
            Self::Enabled => "Enable pi-tidy across the transcript",
        }
    }

    pub(crate) const fn needs_reload(self) -> bool {
        // Direct Ratatui widget renderers read live from `TidyUiState`, so all 29 settings
        // apply live immediately; reload is unnecessary unless external presenters need sync.
        let _ = self;
        false
    }

    pub(crate) fn format_value(self, tidy: &TidyConfig) -> String {
        match self {
            Self::CollapseTurns => tidy.collapse_turns.as_str().to_string(),
            Self::GroupTools => tidy.group_tools.to_string(),
            Self::Style => tidy.style.as_str().to_string(),
            Self::BashResultLines => tidy.bash_result_lines.to_string(),
            Self::GroupOpen => tidy.group_open.to_string(),
            Self::ToolRowLines => tidy.tool_row_lines.to_string(),
            Self::WriteLines => tidy.write_lines.to_string(),
            Self::SplitDiff => tidy.split_diff.to_string(),
            Self::DiffLines => tidy.diff_lines.to_string(),
            Self::DiffContext => tidy.diff_context.to_string(),
            Self::FinalReplyStyle => format_surface_style(tidy.final_reply_style, tidy.style),
            Self::UserMessageStyle => format_surface_style(tidy.user_message_style, tidy.style),
            Self::UserMessageFill => tidy.user_message_fill.to_string(),
            Self::UserMessageAlign => tidy.user_message_align.as_str().to_string(),
            Self::UserMessageTime => tidy.user_message_time.to_string(),
            Self::MessageHeaderStyle => tidy.message_header_style.as_str().to_string(),
            Self::ReplyMetrics => tidy.reply_metrics.to_string(),
            Self::Icons => tidy.icons.to_string(),
            Self::HighlightBash => tidy.highlight_bash.to_string(),
            Self::CodeBlocks => tidy.code_blocks.to_string(),
            Self::RenderMarkdown => tidy.render_markdown.to_string(),
            Self::RenderLatex => tidy.render_latex.to_string(),
            Self::HexSwatches => tidy.hex_swatches.to_string(),
            Self::FrameMessages => tidy.frame_messages.to_string(),
            Self::DedupeErrors => tidy.dedupe_errors.to_string(),
            Self::CleanCopy => tidy.clean_copy.to_string(),
            Self::BackgroundJobs => tidy.background_jobs.to_string(),
            Self::HideJobNotifications => tidy.hide_job_notifications.to_string(),
            Self::Enabled => tidy.enabled.to_string(),
        }
    }

    pub(crate) fn is_dirty(self, init: &TidyConfig, cur: &TidyConfig) -> bool {
        match self {
            Self::CollapseTurns => cur.collapse_turns != init.collapse_turns,
            Self::GroupTools => cur.group_tools != init.group_tools,
            Self::Style => cur.style != init.style,
            Self::BashResultLines => cur.bash_result_lines != init.bash_result_lines,
            Self::GroupOpen => cur.group_open != init.group_open,
            Self::ToolRowLines => cur.tool_row_lines != init.tool_row_lines,
            Self::WriteLines => cur.write_lines != init.write_lines,
            Self::SplitDiff => cur.split_diff != init.split_diff,
            Self::DiffLines => cur.diff_lines != init.diff_lines,
            Self::DiffContext => cur.diff_context != init.diff_context,
            Self::FinalReplyStyle => cur.final_reply_style != init.final_reply_style,
            Self::UserMessageStyle => cur.user_message_style != init.user_message_style,
            Self::UserMessageFill => cur.user_message_fill != init.user_message_fill,
            Self::UserMessageAlign => cur.user_message_align != init.user_message_align,
            Self::UserMessageTime => cur.user_message_time != init.user_message_time,
            Self::MessageHeaderStyle => cur.message_header_style != init.message_header_style,
            Self::ReplyMetrics => cur.reply_metrics != init.reply_metrics,
            Self::Icons => cur.icons != init.icons,
            Self::HighlightBash => cur.highlight_bash != init.highlight_bash,
            Self::CodeBlocks => cur.code_blocks != init.code_blocks,
            Self::RenderMarkdown => cur.render_markdown != init.render_markdown,
            Self::RenderLatex => cur.render_latex != init.render_latex,
            Self::HexSwatches => cur.hex_swatches != init.hex_swatches,
            Self::FrameMessages => cur.frame_messages != init.frame_messages,
            Self::DedupeErrors => cur.dedupe_errors != init.dedupe_errors,
            Self::CleanCopy => cur.clean_copy != init.clean_copy,
            Self::BackgroundJobs => cur.background_jobs != init.background_jobs,
            Self::HideJobNotifications => cur.hide_job_notifications != init.hide_job_notifications,
            Self::Enabled => cur.enabled != init.enabled,
        }
    }

    pub(crate) fn cycle(self, tidy: &mut TidyConfig, initial: &TidyConfig, delta: i8) {
        match self {
            Self::CollapseTurns => {
                tidy.collapse_turns = cycle_slice(
                    &[
                        TidyCollapseTurns::AfterRun,
                        TidyCollapseTurns::Live,
                        TidyCollapseTurns::Off,
                    ],
                    tidy.collapse_turns,
                    delta,
                );
            }
            Self::GroupTools => tidy.group_tools = !tidy.group_tools,
            Self::Style => {
                tidy.style = cycle_slice(&[TidyStyle::Rail, TidyStyle::Frame], tidy.style, delta);
            }
            Self::BashResultLines => {
                tidy.bash_result_lines = cycle_number_presets(
                    &[0, 1, 2, 3, 5, 10],
                    tidy.bash_result_lines,
                    Some(initial.bash_result_lines),
                    delta,
                );
            }
            Self::GroupOpen => tidy.group_open = !tidy.group_open,
            Self::ToolRowLines => {
                tidy.tool_row_lines = if tidy.tool_row_lines >= 2 { 1 } else { 2 };
            }
            Self::WriteLines => {
                tidy.write_lines = cycle_number_presets(
                    &[0, 2, 5, 10, 20],
                    tidy.write_lines,
                    Some(initial.write_lines),
                    delta,
                );
            }
            Self::SplitDiff => tidy.split_diff = !tidy.split_diff,
            Self::DiffLines => {
                tidy.diff_lines = cycle_number_presets(
                    &[0, 3, 5, 10, 20, 40],
                    tidy.diff_lines,
                    Some(initial.diff_lines),
                    delta,
                );
            }
            Self::DiffContext => {
                tidy.diff_context = cycle_number_presets(
                    &[0, 1, 2, 3, 4],
                    tidy.diff_context,
                    Some(initial.diff_context),
                    delta,
                );
            }
            Self::FinalReplyStyle => {
                tidy.final_reply_style = cycle_slice(
                    &[
                        TidySurfaceStyle::FollowStyle,
                        TidySurfaceStyle::Rail,
                        TidySurfaceStyle::Frame,
                        TidySurfaceStyle::Off,
                    ],
                    tidy.final_reply_style,
                    delta,
                );
            }
            Self::UserMessageStyle => {
                tidy.user_message_style = cycle_slice(
                    &[
                        TidySurfaceStyle::FollowStyle,
                        TidySurfaceStyle::Rail,
                        TidySurfaceStyle::Frame,
                        TidySurfaceStyle::Off,
                    ],
                    tidy.user_message_style,
                    delta,
                );
            }
            Self::UserMessageFill => tidy.user_message_fill = !tidy.user_message_fill,
            Self::UserMessageAlign => {
                tidy.user_message_align = cycle_slice(
                    &[TidyAlign::Left, TidyAlign::Right],
                    tidy.user_message_align,
                    delta,
                );
            }
            Self::UserMessageTime => tidy.user_message_time = !tidy.user_message_time,
            Self::MessageHeaderStyle => {
                tidy.message_header_style = cycle_slice(
                    &[TidyHeaderStyle::Inline, TidyHeaderStyle::Split],
                    tidy.message_header_style,
                    delta,
                );
            }
            Self::ReplyMetrics => tidy.reply_metrics = !tidy.reply_metrics,
            Self::Icons => tidy.icons = !tidy.icons,
            Self::HighlightBash => tidy.highlight_bash = !tidy.highlight_bash,
            Self::CodeBlocks => tidy.code_blocks = !tidy.code_blocks,
            Self::RenderMarkdown => tidy.render_markdown = !tidy.render_markdown,
            Self::RenderLatex => tidy.render_latex = !tidy.render_latex,
            Self::HexSwatches => tidy.hex_swatches = !tidy.hex_swatches,
            Self::FrameMessages => tidy.frame_messages = !tidy.frame_messages,
            Self::DedupeErrors => tidy.dedupe_errors = !tidy.dedupe_errors,
            Self::CleanCopy => tidy.clean_copy = !tidy.clean_copy,
            Self::BackgroundJobs => tidy.background_jobs = !tidy.background_jobs,
            Self::HideJobNotifications => {
                tidy.hide_job_notifications = !tidy.hide_job_notifications;
            }
            Self::Enabled => tidy.enabled = !tidy.enabled,
        }
    }
}

fn format_surface_style(value: TidySurfaceStyle, base: TidyStyle) -> String {
    match value {
        TidySurfaceStyle::FollowStyle => format!("follow style ({})", base.as_str()),
        other => other.as_str().to_string(),
    }
}

fn cycle_slice<T: Copy + PartialEq>(choices: &[T], current: T, delta: i8) -> T {
    let idx = choices.iter().position(|&c| c == current).unwrap_or(0) as isize;
    let len = choices.len() as isize;
    let next = (idx + isize::from(delta)).rem_euclid(len) as usize;
    choices[next]
}

fn cycle_number_presets(
    presets: &[usize],
    current: usize,
    initial_custom: Option<usize>,
    delta: i8,
) -> usize {
    let mut choices: Vec<usize> = presets.to_vec();
    if let Some(init) = initial_custom
        && !choices.contains(&init)
    {
        choices.push(init);
    }
    if !choices.contains(&current) {
        choices.push(current);
    }
    choices.sort_unstable();
    cycle_slice(&choices, current, delta)
}

pub(crate) fn build_diff_patch(initial: &TidyConfig, cur: &TidyConfig) -> TidySettingsOutcome {
    let mut changed_keys = Vec::new();
    let mut patch = TidyConfigPatch::default();
    let mut needs_reload = false;

    for &row in TidySettingId::ALL {
        if !row.is_dirty(initial, cur) {
            continue;
        }
        changed_keys.push(row.id());
        if row.needs_reload() {
            needs_reload = true;
        }
        match row {
            TidySettingId::CollapseTurns => patch.collapse_turns = Some(cur.collapse_turns),
            TidySettingId::GroupTools => patch.group_tools = Some(cur.group_tools),
            TidySettingId::Style => patch.style = Some(cur.style),
            TidySettingId::BashResultLines => {
                patch.bash_result_lines = Some(cur.bash_result_lines);
            }
            TidySettingId::GroupOpen => patch.group_open = Some(cur.group_open),
            TidySettingId::ToolRowLines => patch.tool_row_lines = Some(cur.tool_row_lines),
            TidySettingId::WriteLines => patch.write_lines = Some(cur.write_lines),
            TidySettingId::SplitDiff => patch.split_diff = Some(cur.split_diff),
            TidySettingId::DiffLines => patch.diff_lines = Some(cur.diff_lines),
            TidySettingId::DiffContext => patch.diff_context = Some(cur.diff_context),
            TidySettingId::FinalReplyStyle => {
                patch.final_reply_style = Some(cur.final_reply_style);
            }
            TidySettingId::UserMessageStyle => {
                patch.user_message_style = Some(cur.user_message_style);
            }
            TidySettingId::UserMessageFill => {
                patch.user_message_fill = Some(cur.user_message_fill);
            }
            TidySettingId::UserMessageAlign => {
                patch.user_message_align = Some(cur.user_message_align);
            }
            TidySettingId::UserMessageTime => {
                patch.user_message_time = Some(cur.user_message_time);
            }
            TidySettingId::MessageHeaderStyle => {
                patch.message_header_style = Some(cur.message_header_style);
            }
            TidySettingId::ReplyMetrics => patch.reply_metrics = Some(cur.reply_metrics),
            TidySettingId::Icons => patch.icons = Some(cur.icons),
            TidySettingId::HighlightBash => patch.highlight_bash = Some(cur.highlight_bash),
            TidySettingId::CodeBlocks => patch.code_blocks = Some(cur.code_blocks),
            TidySettingId::RenderMarkdown => patch.render_markdown = Some(cur.render_markdown),
            TidySettingId::RenderLatex => patch.render_latex = Some(cur.render_latex),
            TidySettingId::HexSwatches => patch.hex_swatches = Some(cur.hex_swatches),
            TidySettingId::FrameMessages => patch.frame_messages = Some(cur.frame_messages),
            TidySettingId::DedupeErrors => patch.dedupe_errors = Some(cur.dedupe_errors),
            TidySettingId::CleanCopy => patch.clean_copy = Some(cur.clean_copy),
            TidySettingId::BackgroundJobs => patch.background_jobs = Some(cur.background_jobs),
            TidySettingId::HideJobNotifications => {
                patch.hide_job_notifications = Some(cur.hide_job_notifications);
            }
            TidySettingId::Enabled => patch.enabled = Some(cur.enabled),
        }
    }

    TidySettingsOutcome {
        target_scope: None,
        changed_keys,
        patch,
        needs_reload,
    }
}

fn selector_query_matches(haystack: &str, query: &str) -> bool {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return true;
    }
    let hay = haystack.to_ascii_lowercase();
    q.split_whitespace().all(|tok| hay.contains(tok))
}

fn centered_window(selected: usize, total: usize, max_visible: usize) -> (usize, usize) {
    if total <= max_visible {
        return (0, total);
    }
    let half = max_visible / 2;
    let start = selected
        .saturating_sub(half)
        .min(total.saturating_sub(max_visible));
    (start, (start + max_visible).min(total))
}

fn truncate_end(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let budget = max_width - 1;
    let mut used = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > budget {
            break;
        }
        used += cw;
        out.push(ch);
    }
    out.push('…');
    out
}

/// Interactive `/tidy settings` Ratatui overlay mounted in the host's bottom pane.
pub(crate) struct TidySettingsOverlay {
    ui_state: Arc<TidyUiState>,
    effective_initial: TidyConfig,
    scopes: Vec<TidySettingsScopeEntry>,
    active_scope_idx: usize,
    editing: TidyConfig,
    layered_preview: bool,
    query: String,
    selected: usize,
    status_notice: Option<String>,
}

impl TidySettingsOverlay {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(ui_state: Arc<TidyUiState>, settings_path_label: Option<String>) -> Self {
        let initial = ui_state.config();
        let location = settings_path_label.unwrap_or_else(|| "~/.pi/agent/settings.json".into());
        let entry = TidySettingsScopeEntry {
            info: PluginSettingsScopeInfo::writable("default", "default")
                .with_location(location)
                .with_default(true),
            raw_namespace: None,
            base_config: initial.clone(),
            shadowed_keys: BTreeMap::new(),
        };
        Self {
            ui_state,
            effective_initial: initial.clone(),
            scopes: vec![entry],
            active_scope_idx: 0,
            editing: initial,
            layered_preview: false,
            query: String::new(),
            selected: 0,
            status_notice: None,
        }
    }

    pub(crate) fn from_scopes(ui_state: Arc<TidyUiState>, resolved: ResolvedTidyScopes) -> Self {
        let effective_initial = ui_state.config();
        let initial_idx = resolved
            .initial_idx
            .min(resolved.entries.len().saturating_sub(1));
        let editing = resolved
            .entries
            .get(initial_idx)
            .map(|entry| entry.base_config.clone())
            .unwrap_or_else(|| effective_initial.clone());
        Self {
            ui_state,
            effective_initial,
            scopes: resolved.entries,
            active_scope_idx: initial_idx,
            editing,
            layered_preview: true,
            query: String::new(),
            selected: 0,
            status_notice: None,
        }
    }

    fn active_scope(&self) -> &TidySettingsScopeEntry {
        &self.scopes[self.active_scope_idx]
    }

    fn active_base_config(&self) -> &TidyConfig {
        &self.active_scope().base_config
    }

    fn show_scope_badge(&self) -> bool {
        self.scopes.len() > 1 || !self.active_scope().info.id.eq_ignore_ascii_case("default")
    }

    fn active_location_label(&self) -> &str {
        self.active_scope()
            .info
            .location
            .as_deref()
            .unwrap_or(&self.active_scope().info.label)
    }

    fn filtered_rows(&self) -> Vec<TidySettingId> {
        TidySettingId::ALL
            .iter()
            .copied()
            .filter(|row| {
                let hay = format!("{} {}", row.id(), row.description());
                selector_query_matches(&hay, &self.query)
            })
            .collect()
    }

    fn clamp_selection(&mut self, len: usize) {
        if len == 0 {
            self.selected = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
        }
    }

    fn sync_live_preview(&self) {
        if !self.layered_preview {
            self.ui_state.set_config(self.editing.clone());
            return;
        }
        let diff = build_diff_patch(self.active_base_config(), &self.editing);
        let patch_json = diff.patch.to_json_patch();
        let mut merged: Option<serde_json::Value> = None;
        for (idx, scope) in self.scopes.iter().enumerate() {
            let layer = if idx == self.active_scope_idx && !diff.patch.is_empty() {
                apply_namespace_patch(scope.raw_namespace.as_ref(), patch_json.clone(), "tidy")
                    .ok()
                    .flatten()
            } else {
                scope.raw_namespace.clone()
            };
            merged = merge_settings_values(merged.as_ref(), layer.as_ref());
        }
        self.ui_state
            .set_config(TidyConfig::from_settings(merged.as_ref()));
    }

    fn switch_scope(&mut self, delta: isize) {
        self.status_notice = None;
        let writable_indices: Vec<usize> = self
            .scopes
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| entry.info.writable.then_some(idx))
            .collect();
        if writable_indices.len() <= 1 {
            if let Some(blocked) = self
                .scopes
                .iter()
                .find(|entry| !entry.info.writable && entry.info.unavailable_reason.is_some())
            {
                let reason = blocked.info.unavailable_reason.as_deref().unwrap_or("");
                self.status_notice = Some(format!("{} unavailable: {reason}", blocked.info.label));
            }
            return;
        }

        let pending = build_diff_patch(self.active_base_config(), &self.editing).patch;
        let current_pos = writable_indices
            .iter()
            .position(|&idx| idx == self.active_scope_idx)
            .unwrap_or(0) as isize;
        let len = writable_indices.len() as isize;
        let next_pos = (current_pos + delta).rem_euclid(len) as usize;
        self.active_scope_idx = writable_indices[next_pos];
        self.editing = self.active_base_config().clone();
        self.editing.apply_patch(&pending);
        self.sync_live_preview();
    }

    fn cycle_selected(&mut self, delta: i8) {
        self.status_notice = None;
        let rows = self.filtered_rows();
        self.clamp_selection(rows.len());
        let Some(&row) = rows.get(self.selected) else {
            return;
        };
        let base = self.active_base_config().clone();
        row.cycle(&mut self.editing, &base, delta);
        self.sync_live_preview();
    }

    fn render_lines(&self, area: Rect, host: &dyn TuiHost) -> Vec<Line<'static>> {
        let theme = host.theme();
        let width = usize::from(area.width.max(24));
        let inner = width.saturating_sub(2).max(20);
        let rows = self.filtered_rows();
        let selected = if rows.is_empty() {
            0
        } else {
            self.selected.min(rows.len() - 1)
        };

        let active_scope = self.active_scope();
        let base = &active_scope.base_config;
        let current = &self.editing;
        let diff = build_diff_patch(base, current);

        let border_style = theme.fg(ThemeToken::Accent);
        let mut body: Vec<Vec<Span<'static>>> = Vec::new();

        if !self.query.is_empty() {
            body.push(vec![
                Span::styled("  filter: ", theme.fg(ThemeToken::Muted)),
                Span::styled(
                    truncate_end(&self.query, inner.saturating_sub(10)),
                    theme.fg(ThemeToken::Accent),
                ),
            ]);
            body.push(Vec::new());
        }

        let overhead = 8 + if self.query.is_empty() { 0 } else { 2 };
        let list_budget = usize::from(area.height)
            .saturating_sub(overhead)
            .clamp(3, 12);

        if rows.is_empty() {
            body.push(vec![Span::styled(
                truncate_end("  No matching settings — Backspace to clear filter", inner),
                theme.fg(ThemeToken::Muted),
            )]);
        } else {
            let (start, end) = centered_window(selected, rows.len(), list_budget);
            let label_width = TidySettingId::ALL
                .iter()
                .map(|r| UnicodeWidthStr::width(r.id()))
                .max()
                .unwrap_or(20)
                .min(22);

            for (idx, &row) in rows.iter().enumerate().take(end).skip(start) {
                let is_sel = idx == selected;
                let dirty = row.is_dirty(base, current);
                let shadowed_by = active_scope.shadowed_keys.get(row.id());
                let shadow_tag = shadowed_by.map(|scope| format!(" ({scope})"));
                let shadow_width = shadow_tag
                    .as_deref()
                    .map(UnicodeWidthStr::width)
                    .unwrap_or(0);
                let name = row.id();
                let pad = label_width.saturating_sub(UnicodeWidthStr::width(name));
                let padded_name = format!("{name}{}", " ".repeat(pad));
                let formatted = row.format_value(current);
                let fixed =
                    2 + label_width + 2 + if is_sel { 4 } else { 0 } + if dirty { 2 } else { 0 };
                let show_shadow_tag =
                    shadow_width > 0 && inner.saturating_sub(fixed + shadow_width) >= 6;
                let value_budget = inner
                    .saturating_sub(fixed + if show_shadow_tag { shadow_width } else { 0 })
                    .max(4);
                let clipped_val = truncate_end(&formatted, value_budget);

                let mut spans = Vec::new();
                if is_sel {
                    spans.push(Span::styled("▸ ", theme.fg(ThemeToken::Accent)));
                    spans.push(Span::styled(
                        padded_name,
                        theme.fg(ThemeToken::Accent).add_modifier(Modifier::BOLD),
                    ));
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled("◂ ", theme.fg(ThemeToken::Dim)));
                    spans.push(Span::styled(
                        clipped_val,
                        theme.fg(ThemeToken::Accent).add_modifier(Modifier::BOLD),
                    ));
                    spans.push(Span::styled(" ▸", theme.fg(ThemeToken::Dim)));
                } else {
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled(
                        padded_name,
                        if dirty {
                            theme.fg(ThemeToken::Text)
                        } else {
                            theme.fg(ThemeToken::Muted)
                        },
                    ));
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled(
                        clipped_val,
                        if dirty {
                            theme.fg(ThemeToken::Warning)
                        } else {
                            theme.fg(ThemeToken::ToolOutput)
                        },
                    ));
                }
                if show_shadow_tag && let Some(tag) = shadow_tag {
                    spans.push(Span::styled(tag, theme.fg(ThemeToken::Dim)));
                }
                if dirty {
                    spans.push(Span::styled(" ●", theme.fg(ThemeToken::Warning)));
                }
                body.push(spans);
            }

            if start > 0 || end < rows.len() {
                body.push(vec![Span::styled(
                    format!("  ({}/{})", selected + 1, rows.len()),
                    theme.fg(ThemeToken::Dim),
                )]);
            }

            if let Some(&active) = rows.get(selected) {
                body.push(Vec::new());
                let desc = match active_scope.shadowed_keys.get(active.id()) {
                    Some(overrider) => {
                        format!("{} · overridden by {overrider}", active.description())
                    }
                    None => active.description().to_string(),
                };
                body.push(vec![Span::styled(
                    format!("  {}", truncate_end(&desc, inner.saturating_sub(2))),
                    theme.fg(ThemeToken::Muted),
                )]);
            }
        }

        body.push(Vec::new());
        let status_budget = inner.saturating_sub(2);
        let mut status_spans = vec![Span::raw("  ")];
        if let Some(notice) = &self.status_notice {
            status_spans.push(Span::styled(
                truncate_end(notice, status_budget),
                theme.fg(ThemeToken::Warning),
            ));
        } else if !diff.changed_keys.is_empty() {
            let changed_text = format!("{} changed", diff.changed_keys.len());
            let mode_text = if diff.needs_reload {
                "will reload"
            } else {
                "live"
            };
            let shadowed_scope = diff
                .changed_keys
                .iter()
                .find_map(|key| active_scope.shadowed_keys.get(*key));
            let mut used = UnicodeWidthStr::width(changed_text.as_str());
            status_spans.push(Span::styled(changed_text, theme.fg(ThemeToken::Warning)));
            if used + 3 + mode_text.len() <= status_budget {
                status_spans.push(Span::styled(" · ", theme.fg(ThemeToken::Dim)));
                status_spans.push(Span::styled(
                    mode_text,
                    if diff.needs_reload {
                        theme.fg(ThemeToken::Warning)
                    } else {
                        theme.fg(ThemeToken::Success)
                    },
                ));
                used += 3 + mode_text.len();
            }
            if let Some(overrider) = shadowed_scope {
                let warn = format!("shadowed by {overrider}");
                let remaining = status_budget.saturating_sub(used + 3);
                if remaining >= 8 {
                    status_spans.push(Span::styled(" · ", theme.fg(ThemeToken::Dim)));
                    status_spans.push(Span::styled(
                        truncate_end(&warn, remaining),
                        theme.fg(ThemeToken::Warning),
                    ));
                }
            } else {
                let loc = self.active_location_label();
                let remaining = status_budget.saturating_sub(used + 3);
                if remaining >= 8 {
                    status_spans.push(Span::styled(" · ", theme.fg(ThemeToken::Dim)));
                    status_spans.push(Span::styled(
                        truncate_end(loc, remaining),
                        theme.fg(ThemeToken::Dim),
                    ));
                }
            }
        } else {
            let loc = self.active_location_label();
            if active_scope.shadowed_keys.is_empty() {
                status_spans.push(Span::styled(
                    truncate_end(loc, status_budget),
                    theme.fg(ThemeToken::Dim),
                ));
            } else {
                let first_scope = active_scope
                    .shadowed_keys
                    .values()
                    .next()
                    .map(String::as_str)
                    .unwrap_or("higher scope");
                let note = format!(
                    "{first_scope} overrides {}",
                    active_scope.shadowed_keys.len()
                );
                let combined = format!("{loc} · {note}");
                if UnicodeWidthStr::width(combined.as_str()) <= status_budget {
                    status_spans.push(Span::styled(loc.to_string(), theme.fg(ThemeToken::Dim)));
                    status_spans.push(Span::styled(" · ", theme.fg(ThemeToken::Dim)));
                    status_spans.push(Span::styled(note, theme.fg(ThemeToken::Warning)));
                } else {
                    status_spans.push(Span::styled(
                        truncate_end(&combined, status_budget),
                        theme.fg(ThemeToken::Dim),
                    ));
                }
            }
        }
        body.push(status_spans);

        let hint_text = if self.scopes.len() > 1 {
            "↑↓ move · ←→/Space change · Tab scope · type filter · Enter save · Esc cancel"
        } else {
            "↑↓ move · ←→/Space change · type filter · Enter save · Esc cancel"
        };
        body.push(vec![Span::styled(
            format!("  {}", truncate_end(hint_text, inner.saturating_sub(2))),
            theme.fg(ThemeToken::Dim),
        )]);

        let mut lines = Vec::with_capacity(body.len() + 2);
        let mut top_spans = vec![
            Span::styled("╭─ ", border_style),
            Span::styled(
                "tidy settings",
                theme.fg(ThemeToken::Accent).add_modifier(Modifier::BOLD),
            ),
        ];
        let mut top_used = 3 + "tidy settings".len();
        if self.show_scope_badge() {
            let scope_badge = format!(" [{}]", active_scope.info.label);
            let badge_width = UnicodeWidthStr::width(scope_badge.as_str());
            if top_used + badge_width + 2 <= width {
                top_used += badge_width;
                let scope_token = if active_scope.info.is_default {
                    ThemeToken::Muted
                } else {
                    ThemeToken::Success
                };
                top_spans.push(Span::styled(
                    scope_badge,
                    theme.fg(scope_token).add_modifier(Modifier::BOLD),
                ));
            }
        }
        if !diff.changed_keys.is_empty() {
            let badge = format!(" ● {}", diff.changed_keys.len());
            let badge_width = UnicodeWidthStr::width(badge.as_str());
            if top_used + badge_width + 2 <= width {
                top_used += badge_width;
                top_spans.push(Span::styled(badge, theme.fg(ThemeToken::Warning)));
            }
        }
        top_spans.push(Span::styled(" ", border_style));
        top_used += 1;
        let top_fill = width.saturating_sub(top_used + 1);
        if top_fill > 0 {
            top_spans.push(Span::styled("─".repeat(top_fill), border_style));
        }
        top_spans.push(Span::styled("╮", border_style));
        lines.push(Line::from(top_spans));

        for row_spans in body {
            let used: usize = row_spans
                .iter()
                .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                .sum();
            let pad = inner.saturating_sub(used);
            let mut framed = Vec::with_capacity(row_spans.len() + 3);
            framed.push(Span::styled("│", border_style));
            framed.extend(row_spans);
            if pad > 0 {
                framed.push(Span::raw(" ".repeat(pad)));
            }
            framed.push(Span::styled("│", border_style));
            lines.push(Line::from(framed));
        }

        lines.push(Line::from(Span::styled(
            format!("╰{}╯", "─".repeat(inner)),
            border_style,
        )));
        lines
    }
}

impl TuiOverlay for TidySettingsOverlay {
    type Output = TidySettingsOutcome;

    fn title(&self) -> &str {
        "tidy settings"
    }

    fn desired_height(&self, _width: u16, max_height: u16) -> u16 {
        let rows = self.filtered_rows().len().clamp(1, 12);
        let filter_rows = if self.query.is_empty() { 0 } else { 2 };
        // Borders (2) + list rows + counter/desc/status/hints (~7) + filter
        let desired = (rows + 9 + filter_rows) as u16;
        desired.min(max_height.max(6))
    }

    fn render(&self, area: Rect, buf: &mut Buffer, host: &dyn TuiHost) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        Clear.render(area, buf);
        let lines = self.render_lines(area, host);
        for (offset, line) in lines.into_iter().take(usize::from(area.height)).enumerate() {
            let row_area = Rect {
                x: area.x,
                y: area.y + offset as u16,
                width: area.width,
                height: 1,
            };
            line.render(row_area, buf);
        }
    }

    fn handle_key(&mut self, key: TuiKeyEvent) -> TuiOverlayUpdate<Self::Output> {
        let len = self.filtered_rows().len();
        self.clamp_selection(len);
        match (key.code, key.modifiers.ctrl) {
            (TuiKeyCode::Esc, _) | (TuiKeyCode::Char('c'), true) => TuiOverlayUpdate::Cancel,
            (TuiKeyCode::Enter, _) | (TuiKeyCode::Char('s'), true) => {
                let mut outcome = build_diff_patch(self.active_base_config(), &self.editing);
                if self.layered_preview {
                    outcome.target_scope = Some(self.active_scope().info.id.clone());
                }
                TuiOverlayUpdate::Complete(outcome)
            }
            (TuiKeyCode::Tab, false) => {
                self.switch_scope(1);
                TuiOverlayUpdate::Handled
            }
            (TuiKeyCode::BackTab, _) => {
                self.switch_scope(-1);
                TuiOverlayUpdate::Handled
            }
            (TuiKeyCode::Up, _) | (TuiKeyCode::Char('p'), true) => {
                self.status_notice = None;
                if len > 0 {
                    self.selected = if self.selected == 0 {
                        len - 1
                    } else {
                        self.selected - 1
                    };
                }
                TuiOverlayUpdate::Handled
            }
            (TuiKeyCode::Down, _) | (TuiKeyCode::Char('n'), true) => {
                self.status_notice = None;
                if len > 0 {
                    self.selected = (self.selected + 1) % len;
                }
                TuiOverlayUpdate::Handled
            }
            (TuiKeyCode::Home, _) => {
                self.status_notice = None;
                self.selected = 0;
                TuiOverlayUpdate::Handled
            }
            (TuiKeyCode::End, _) => {
                self.status_notice = None;
                self.selected = len.saturating_sub(1);
                TuiOverlayUpdate::Handled
            }
            (TuiKeyCode::PageUp, _) => {
                self.status_notice = None;
                self.selected = self.selected.saturating_sub(6);
                TuiOverlayUpdate::Handled
            }
            (TuiKeyCode::PageDown, _) => {
                self.status_notice = None;
                if len > 0 {
                    self.selected = (self.selected + 6).min(len - 1);
                }
                TuiOverlayUpdate::Handled
            }
            (TuiKeyCode::Left, _) => {
                self.cycle_selected(-1);
                TuiOverlayUpdate::Handled
            }
            (TuiKeyCode::Right, _) | (TuiKeyCode::Char(' '), false) => {
                self.cycle_selected(1);
                TuiOverlayUpdate::Handled
            }
            (TuiKeyCode::Backspace, _) => {
                self.status_notice = None;
                self.query.pop();
                self.selected = 0;
                TuiOverlayUpdate::Handled
            }
            (TuiKeyCode::Char('u'), true) => {
                self.status_notice = None;
                self.query.clear();
                self.selected = 0;
                TuiOverlayUpdate::Handled
            }
            (TuiKeyCode::Char(c), false) if !key.modifiers.alt && !c.is_control() => {
                self.status_notice = None;
                self.query.push(c);
                self.selected = 0;
                TuiOverlayUpdate::Handled
            }
            _ => TuiOverlayUpdate::Ignored,
        }
    }

    fn on_cancel(&mut self) {
        self.ui_state.set_config(self.effective_initial.clone());
    }
}
