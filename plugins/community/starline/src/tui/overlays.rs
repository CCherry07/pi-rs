//! Interactive Ratatui overlays for `pi-plugin-starline`:
//! - [`StarlineSettingsOverlay`]: `BottomPane` live-preview configuration panel for `/starline`
//! - [`PillPopoverOverlay`]: `Popover` anchored detail bubble for `context`, `git`, `queue`,
//!   `subagents`, and `tps` pills.

use std::cell::Cell;
use std::sync::Arc;

use pi_core::AbortHandle;
use pi_plugin::ActivityStatus;
use pi_plugin::ratatui::buffer::Buffer;
use pi_plugin::ratatui::layout::Rect;
use pi_plugin::ratatui::style::{Color, Modifier, Style};
use pi_plugin::ratatui::text::{Line, Span};
use pi_plugin::ratatui::{
    ThemeBgToken, ThemeToken, TuiEffect, TuiHost, TuiKeyCode, TuiKeyEvent, TuiMouseButton,
    TuiMouseEvent, TuiMouseEventKind, TuiOverlay, TuiOverlayPlacement, TuiOverlayUpdate,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::config::{StarlineConfig, StarlineConfigPatch, StarlineIconMode, StarlineSegment};
use crate::context_breakdown::{
    GRID_COLUMNS, GRID_ROWS, StarlineContextBreakdown, format_breakdown_note, format_share_percent,
};
use crate::tui::footer::format_compact_tokens;

use super::state::StarlineUiState;

/// Outcome returned when saving [`StarlineSettingsOverlay`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StarlineSettingsOutcome {
    pub(crate) target_scope: Option<String>,
    pub(crate) patch: StarlineConfigPatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsRow {
    Enabled,
    IconMode,
    ProbeGit,
    ProbeRuntime,
    EditorHint,
    Segment(StarlineSegment),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsHeaderAction {
    Save,
    Cancel,
}

/// Interactive `/starline` settings panel with live footer preview and mouse selection.
pub(crate) struct StarlineSettingsOverlay {
    ui_state: Arc<StarlineUiState>,
    original: StarlineConfig,
    draft: StarlineConfig,
    target_scope: Option<String>,
    scope_label: String,
    selected: usize,
    scroll: usize,
    rows: Vec<SettingsRow>,
    hovered_action: Option<SettingsHeaderAction>,
    last_list_height: Cell<usize>,
}

impl StarlineSettingsOverlay {
    pub(crate) fn new(
        ui_state: Arc<StarlineUiState>,
        target_scope: Option<String>,
        scope_label: String,
    ) -> Self {
        let original = ui_state.config();
        let draft = original.clone();
        let rows = build_settings_rows(&draft);
        Self {
            ui_state,
            original,
            draft,
            target_scope,
            scope_label,
            selected: 0,
            scroll: 0,
            rows,
            hovered_action: None,
            last_list_height: Cell::new(12),
        }
    }

    fn save_outcome(&self) -> StarlineSettingsOutcome {
        let patch = StarlineConfigPatch::from_config_diff(&self.original, &self.draft);
        StarlineSettingsOutcome {
            target_scope: self.target_scope.clone(),
            patch,
        }
    }

    fn sync_preview(&mut self) {
        self.rows = build_settings_rows(&self.draft);
        if self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
        self.ui_state.set_config(self.draft.clone());
    }

    fn toggle_selected(&mut self) {
        let Some(row) = self.rows.get(self.selected).copied() else {
            return;
        };
        match row {
            SettingsRow::Enabled => self.draft.enabled = !self.draft.enabled,
            SettingsRow::IconMode => self.draft.icon_mode = self.draft.icon_mode.toggle(),
            SettingsRow::ProbeGit => self.draft.probes.git = !self.draft.probes.git,
            SettingsRow::ProbeRuntime => self.draft.probes.runtime = !self.draft.probes.runtime,
            SettingsRow::EditorHint => {
                self.draft.show_editor_hint = !self.draft.show_editor_hint;
            }
            SettingsRow::Segment(seg) => {
                if let Some(pos) = self.draft.segments.iter().position(|&s| s == seg) {
                    if self.draft.segments.len() > 1 {
                        self.draft.segments.remove(pos);
                    }
                } else {
                    self.draft.segments.push(seg);
                }
            }
        }
        self.sync_preview();
    }

    fn move_selected_segment(&mut self, delta: isize) {
        let Some(SettingsRow::Segment(seg)) = self.rows.get(self.selected).copied() else {
            return;
        };
        let Some(pos) = self.draft.segments.iter().position(|&s| s == seg) else {
            return;
        };
        let target = pos as isize + delta;
        if target < 0 || target as usize >= self.draft.segments.len() {
            return;
        }
        self.draft.segments.swap(pos, target as usize);
        self.sync_preview();
        if let Some(next_row) = self
            .rows
            .iter()
            .position(|&r| r == SettingsRow::Segment(seg))
        {
            self.selected = next_row;
        }
    }
}

fn build_settings_rows(config: &StarlineConfig) -> Vec<SettingsRow> {
    let mut rows = vec![
        SettingsRow::Enabled,
        SettingsRow::IconMode,
        SettingsRow::ProbeGit,
        SettingsRow::ProbeRuntime,
        SettingsRow::EditorHint,
    ];
    for &seg in &config.segments {
        rows.push(SettingsRow::Segment(seg));
    }
    for &seg in StarlineSegment::ALL {
        if !config.segments.contains(&seg) {
            rows.push(SettingsRow::Segment(seg));
        }
    }
    rows
}

impl TuiOverlay for StarlineSettingsOverlay {
    type Output = StarlineSettingsOutcome;

    fn title(&self) -> &str {
        "Starline Settings"
    }

    fn desired_height(&self, _width: u16, max_height: u16) -> u16 {
        let wanted = (self.rows.len() as u16).saturating_add(5).min(18);
        wanted.min(max_height).max(6.min(max_height))
    }

    fn render(&self, area: Rect, buf: &mut Buffer, host: &dyn TuiHost) {
        if area.width < 8 || area.height < 4 {
            return;
        }
        let theme = host.theme();
        let border_style = theme.fg(ThemeToken::BorderAccent);
        let accent = theme.fg(ThemeToken::Accent).add_modifier(Modifier::BOLD);
        let text = theme.fg(ThemeToken::Text);
        let muted = theme.fg(ThemeToken::Muted);
        let dim = theme.fg(ThemeToken::Dim);
        let success = theme.fg(ThemeToken::Success);
        let error = theme.fg(ThemeToken::Error);
        let selected_bg = theme
            .bg(ThemeBgToken::SelectedBg)
            .unwrap_or(Color::DarkGray);

        // Top border
        let rule = "─".repeat(usize::from(area.width));
        buf.set_string(area.x, area.y, &rule, border_style);

        // Title line with clickable [Save] [Cancel] actions on the right.
        let header_buttons = settings_header_buttons(area.width);
        let title_budget = header_buttons
            .map(|((save_start, _), _)| save_start.saturating_sub(1))
            .unwrap_or(area.width);
        let title_line = Line::from(vec![
            Span::styled(" Starline Settings", accent),
            Span::styled(format!("  [{}]", self.scope_label), muted),
        ]);
        paint_line(buf, area.x, area.y + 1, title_budget, &title_line);
        if let Some(((save_start, _), (cancel_start, _))) = header_buttons {
            let save_style = if self.hovered_action == Some(SettingsHeaderAction::Save) {
                success.bg(selected_bg).add_modifier(Modifier::BOLD)
            } else {
                success
            };
            let cancel_style = if self.hovered_action == Some(SettingsHeaderAction::Cancel) {
                error.bg(selected_bg).add_modifier(Modifier::BOLD)
            } else {
                muted
            };
            buf.set_string(area.x + save_start, area.y + 1, "[Save]", save_style);
            buf.set_string(area.x + cancel_start, area.y + 1, "[Cancel]", cancel_style);
        }

        // Hint line
        let hint_line = Line::from(Span::styled(
            " ↑/↓ select · click/Space toggle · [/] reorder pill · Enter save · Esc cancel",
            dim,
        ));
        paint_line(buf, area.x, area.y + 2, area.width, &hint_line);

        let list_y = area.y + 3;
        let list_height = usize::from(area.height.saturating_sub(4));
        self.last_list_height.set(list_height.max(1));
        if list_height > 0 {
            let start = self.scroll.min(self.rows.len().saturating_sub(1));
            for (offset, idx) in (start..self.rows.len()).take(list_height).enumerate() {
                let row_y = list_y + offset as u16;
                let is_sel = idx == self.selected;
                let row_bg = if is_sel { selected_bg } else { Color::Reset };
                if is_sel {
                    let fill = Style::default().bg(selected_bg);
                    for x in area.x..area.right() {
                        buf[(x, row_y)].set_symbol(" ").set_style(fill);
                    }
                }
                let prefix = if is_sel { " ▸ " } else { "   " };
                let row = self.rows[idx];
                let (label, value, active) = match row {
                    SettingsRow::Enabled => (
                        "Enabled".to_string(),
                        if self.draft.enabled { "on" } else { "off" }.to_string(),
                        self.draft.enabled,
                    ),
                    SettingsRow::IconMode => (
                        "Icon mode".to_string(),
                        self.draft.icon_mode.as_str().to_string(),
                        true,
                    ),
                    SettingsRow::ProbeGit => (
                        "Git background probe".to_string(),
                        if self.draft.probes.git { "on" } else { "off" }.to_string(),
                        self.draft.probes.git,
                    ),
                    SettingsRow::ProbeRuntime => (
                        "Runtime background probe".to_string(),
                        if self.draft.probes.runtime {
                            "on"
                        } else {
                            "off"
                        }
                        .to_string(),
                        self.draft.probes.runtime,
                    ),
                    SettingsRow::EditorHint => (
                        "Composer top-border hint".to_string(),
                        if self.draft.show_editor_hint {
                            "on"
                        } else {
                            "off"
                        }
                        .to_string(),
                        self.draft.show_editor_hint,
                    ),
                    SettingsRow::Segment(seg) => {
                        let enabled = self.draft.segments.contains(&seg);
                        let order_tag = self
                            .draft
                            .segments
                            .iter()
                            .position(|&s| s == seg)
                            .map(|p| format!("#{} ", p + 1))
                            .unwrap_or_else(|| "   ".to_string());
                        (
                            format!("Pill {order_tag}{}", seg.label()),
                            if enabled { "shown" } else { "hidden" }.to_string(),
                            enabled,
                        )
                    }
                };
                let label_style = if is_sel {
                    accent
                } else if active {
                    text
                } else {
                    muted
                };
                let val_style = if active { success } else { dim };
                let line = Line::from(vec![
                    Span::styled(prefix, if is_sel { accent } else { dim }),
                    Span::styled(format!("{label:<28}"), label_style),
                    Span::styled(value, val_style),
                ]);
                paint_line_with_bg(buf, area.x, row_y, area.width, &line, row_bg);
            }
        }

        // Bottom border
        if area.height >= 4 {
            buf.set_string(area.x, area.bottom() - 1, &rule, border_style);
        }
    }

    fn handle_key(&mut self, key: TuiKeyEvent) -> TuiOverlayUpdate<Self::Output> {
        match key.code {
            TuiKeyCode::Esc => {
                self.ui_state.set_config(self.original.clone());
                TuiOverlayUpdate::Cancel
            }
            TuiKeyCode::Char('s') if key.modifiers.ctrl => {
                TuiOverlayUpdate::Complete(self.save_outcome())
            }
            TuiKeyCode::Enter => TuiOverlayUpdate::Complete(self.save_outcome()),
            TuiKeyCode::Up | TuiKeyCode::Char('k') => {
                self.hovered_action = None;
                if self.selected > 0 {
                    self.selected -= 1;
                    if self.selected < self.scroll {
                        self.scroll = self.selected;
                    }
                }
                TuiOverlayUpdate::Handled
            }
            TuiKeyCode::Down | TuiKeyCode::Char('j') => {
                self.hovered_action = None;
                if self.selected + 1 < self.rows.len() {
                    self.selected += 1;
                    let visible = self.last_list_height.get().max(1);
                    if self.selected >= self.scroll + visible {
                        self.scroll = self.selected + 1 - visible;
                    }
                }
                TuiOverlayUpdate::Handled
            }
            TuiKeyCode::Char(' ') | TuiKeyCode::Left | TuiKeyCode::Right => {
                self.toggle_selected();
                TuiOverlayUpdate::Handled
            }
            TuiKeyCode::Char('[') | TuiKeyCode::Char('<') => {
                self.move_selected_segment(-1);
                TuiOverlayUpdate::Handled
            }
            TuiKeyCode::Char(']') | TuiKeyCode::Char('>') => {
                self.move_selected_segment(1);
                TuiOverlayUpdate::Handled
            }
            _ => TuiOverlayUpdate::Ignored,
        }
    }

    fn handle_mouse(&mut self, mouse: TuiMouseEvent, area: Rect) -> TuiOverlayUpdate<Self::Output> {
        let (Ok(local_x), Ok(local_y)) = (u16::try_from(mouse.x), u16::try_from(mouse.y)) else {
            return TuiOverlayUpdate::Ignored;
        };
        let list_height = usize::from(area.height.saturating_sub(4));
        let max_scroll = self.rows.len().saturating_sub(list_height.max(1));

        match mouse.kind {
            TuiMouseEventKind::Wheel => {
                let Some(delta) = mouse.wheel_delta else {
                    return TuiOverlayUpdate::Ignored;
                };
                if delta < 0 {
                    self.scroll = self.scroll.saturating_sub(1);
                } else if delta > 0 {
                    self.scroll = (self.scroll + 1).min(max_scroll);
                }
                if list_height > 0 {
                    if self.selected < self.scroll {
                        self.selected = self.scroll;
                    } else if self.selected >= self.scroll + list_height {
                        self.selected =
                            (self.scroll + list_height - 1).min(self.rows.len().saturating_sub(1));
                    }
                }
                TuiOverlayUpdate::Handled
            }
            TuiMouseEventKind::Move => {
                if local_y == 1
                    && let Some(((save_start, save_end), (cancel_start, cancel_end))) =
                        settings_header_buttons(area.width)
                {
                    if local_x >= save_start && local_x < save_end {
                        self.hovered_action = Some(SettingsHeaderAction::Save);
                        return TuiOverlayUpdate::Handled;
                    }
                    if local_x >= cancel_start && local_x < cancel_end {
                        self.hovered_action = Some(SettingsHeaderAction::Cancel);
                        return TuiOverlayUpdate::Handled;
                    }
                }
                self.hovered_action = None;
                if list_height > 0 && local_y >= 3 && local_y < area.height.saturating_sub(1) {
                    let idx = self.scroll + usize::from(local_y - 3);
                    if idx < self.rows.len() {
                        self.selected = idx;
                        return TuiOverlayUpdate::Handled;
                    }
                }
                TuiOverlayUpdate::Ignored
            }
            TuiMouseEventKind::Press if mouse.button == TuiMouseButton::Left => {
                if local_y == 1
                    && let Some(((save_start, save_end), (cancel_start, cancel_end))) =
                        settings_header_buttons(area.width)
                {
                    if local_x >= save_start && local_x < save_end {
                        return TuiOverlayUpdate::Complete(self.save_outcome());
                    }
                    if local_x >= cancel_start && local_x < cancel_end {
                        self.ui_state.set_config(self.original.clone());
                        return TuiOverlayUpdate::Cancel;
                    }
                }
                if list_height > 0 && local_y >= 3 && local_y < area.height.saturating_sub(1) {
                    let idx = self.scroll + usize::from(local_y - 3);
                    if idx < self.rows.len() {
                        self.selected = idx;
                        self.toggle_selected();
                        return TuiOverlayUpdate::Handled;
                    }
                }
                TuiOverlayUpdate::Handled
            }
            _ => TuiOverlayUpdate::Ignored,
        }
    }

    fn on_cancel(&mut self) {
        self.ui_state.set_config(self.original.clone());
    }
}

fn settings_header_buttons(width: u16) -> Option<((u16, u16), (u16, u16))> {
    if width < 38 {
        return None;
    }
    let cancel_end = width.saturating_sub(1);
    let cancel_start = cancel_end.saturating_sub(8); // "[Cancel]"
    let save_end = cancel_start.saturating_sub(1);
    let save_start = save_end.saturating_sub(6); // "[Save]"
    Some(((save_start, save_end), (cancel_start, cancel_end)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PopoverAction {
    NoOp,
    RunCommand(String),
    RunCommands(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PickerRow {
    text: String,
    secondary: Option<String>,
    action: Option<PopoverAction>,
    current: bool,
    is_command_hint: bool,
}

/// Anchored detail & picker popover opened by clicking a Starline footer pill or running `/starline <pill>`.
pub(crate) struct PillPopoverOverlay {
    ui_state: Arc<StarlineUiState>,
    segment: StarlineSegment,
    popover_id: u64,
    anchor_x: u16,
    anchor_y: u16,
    scroll: usize,
    selected: Option<usize>,
    abort: Option<AbortHandle>,
    last_body_rows: Cell<usize>,
}

impl PillPopoverOverlay {
    pub(crate) fn new(
        ui_state: Arc<StarlineUiState>,
        segment: StarlineSegment,
        anchor_x: u16,
        anchor_y: u16,
    ) -> Self {
        let popover_id = ui_state.begin_popover(segment);
        let picker = build_picker_rows(&ui_state, segment);
        let selected = initial_picker_selection(&picker);
        let initial_visible = 12usize;
        let scroll = selected
            .filter(|&sel| sel >= initial_visible)
            .map(|sel| sel + 2 - initial_visible)
            .unwrap_or(0);
        Self {
            ui_state,
            segment,
            popover_id,
            anchor_x,
            anchor_y,
            scroll,
            selected,
            abort: None,
            last_body_rows: Cell::new(initial_visible),
        }
    }

    pub(crate) fn with_abort(mut self, abort: AbortHandle) -> Self {
        self.abort = Some(abort);
        self
    }

    fn execute_action(&mut self, action: PopoverAction) -> TuiOverlayUpdate<()> {
        match action {
            PopoverAction::NoOp => TuiOverlayUpdate::Complete(()),
            PopoverAction::RunCommand(cmd) => {
                if let Some(abort) = self.abort.take() {
                    abort.abort();
                }
                TuiOverlayUpdate::Effect(TuiEffect::RunCommand(cmd))
            }
            PopoverAction::RunCommands(cmds) => {
                if let Some(abort) = self.abort.take() {
                    abort.abort();
                }
                TuiOverlayUpdate::Effect(TuiEffect::batch(
                    cmds.into_iter().map(TuiEffect::RunCommand).collect(),
                ))
            }
        }
    }

    fn display_title(&self) -> String {
        if self.segment == StarlineSegment::Context
            && let Some(breakdown) = self.ui_state.runtime().context_breakdown()
            && let Some(pct) = breakdown.percent()
        {
            let prefix = if breakdown.measured.is_none() {
                "~"
            } else {
                ""
            };
            return format!("Context · {prefix}{:.0}%", pct.clamp(0.0, 100.0));
        }
        self.title().to_string()
    }

    fn border_token(&self) -> ThemeToken {
        let snap = self.ui_state.runtime().snapshot();
        match self.segment {
            StarlineSegment::Model => ThemeToken::Accent,
            StarlineSegment::Thinking => match snap.thinking.trim() {
                "minimal" => ThemeToken::ThinkingMinimal,
                "low" => ThemeToken::ThinkingLow,
                "medium" => ThemeToken::ThinkingMedium,
                "high" => ThemeToken::ThinkingHigh,
                "xhigh" => ThemeToken::ThinkingXhigh,
                "max" => ThemeToken::ThinkingMax,
                _ => ThemeToken::BorderAccent,
            },
            StarlineSegment::Context => {
                if let Some(b) = self.ui_state.runtime().context_breakdown()
                    && let Some(pct) = b.percent()
                {
                    if pct >= 85.0 {
                        return ThemeToken::Error;
                    } else if pct >= 65.0 {
                        return ThemeToken::Warning;
                    } else {
                        return ThemeToken::Success;
                    }
                }
                ThemeToken::BorderAccent
            }
            _ => ThemeToken::BorderAccent,
        }
    }

    fn build_picker_lines(
        &self,
        rows: &[PickerRow],
        host: &dyn TuiHost,
    ) -> Vec<(Line<'static>, bool)> {
        let theme = host.theme();
        let use_nerd =
            self.ui_state.config().icon_mode == StarlineIconMode::Nerd && !theme.ascii_only();
        let text_style = theme.fg(ThemeToken::Text);
        let muted = theme.fg(ThemeToken::Muted);
        let dim = theme.fg(ThemeToken::Dim);
        let accent = theme.fg(ThemeToken::Accent).add_modifier(Modifier::BOLD);
        let success = theme.fg(ThemeToken::Success);

        rows.iter()
            .enumerate()
            .map(|(row_idx, row)| {
                let is_selected = row.action.is_some() && self.selected == Some(row_idx);
                if row.action.is_none() {
                    return (
                        Line::from(Span::styled(format!(" {}", row.text), muted)),
                        false,
                    );
                }
                if row.is_command_hint {
                    let prefix = if use_nerd { " ▸ " } else { " > " };
                    let line = Line::from(vec![
                        Span::styled(prefix, accent),
                        Span::styled(row.text.clone(), if is_selected { accent } else { muted }),
                    ]);
                    return (line, is_selected);
                }
                let bullet = if row.current {
                    if use_nerd { " ● " } else { " * " }
                } else if use_nerd {
                    " ○ "
                } else {
                    "   "
                };
                let bullet_style = if is_selected {
                    accent
                } else if row.current {
                    success
                } else {
                    muted
                };
                let label_style = if is_selected {
                    accent
                } else if row.current {
                    text_style.add_modifier(Modifier::BOLD)
                } else {
                    text_style
                };
                let mut spans = vec![
                    Span::styled(bullet, bullet_style),
                    Span::styled(row.text.clone(), label_style),
                ];
                if let Some(sec) = &row.secondary {
                    spans.push(Span::styled(
                        format!(" {sec}"),
                        if is_selected { text_style } else { dim },
                    ));
                }
                (Line::from(spans), is_selected)
            })
            .collect()
    }

    fn build_lines(&self, host: &dyn TuiHost, inner_w: usize) -> Vec<(Line<'static>, bool)> {
        if matches!(
            self.segment,
            StarlineSegment::Model | StarlineSegment::Thinking | StarlineSegment::Tree
        ) {
            let rows = build_picker_rows(&self.ui_state, self.segment);
            return self.build_picker_lines(&rows, host);
        }

        let theme = host.theme();
        let text = theme.fg(ThemeToken::Text);
        let muted = theme.fg(ThemeToken::Muted);
        let dim = theme.fg(ThemeToken::Dim);
        let accent = theme.fg(ThemeToken::Accent).add_modifier(Modifier::BOLD);
        let success = theme.fg(ThemeToken::Success);
        let warning = theme.fg(ThemeToken::Warning);
        let error = theme.fg(ThemeToken::Error);

        let runtime = self.ui_state.runtime();
        let snap = runtime.snapshot();

        let plain = match self.segment {
            StarlineSegment::Context => {
                let use_nerd = self.ui_state.config().icon_mode == StarlineIconMode::Nerd
                    && !theme.ascii_only();
                if let Some(breakdown) = runtime.context_breakdown() {
                    build_context_grid_lines(&breakdown, &snap, host, use_nerd, inner_w)
                } else {
                    vec![Line::from(Span::styled(
                        " Context window usage pending first model turn",
                        muted,
                    ))]
                }
            }
            StarlineSegment::Git => {
                let mut lines = Vec::new();
                let git = runtime.probes().git_snapshot();
                let Some(git) = git else {
                    lines.push(Line::from(Span::styled(
                        "Background git status probe idle or unavailable.",
                        dim,
                    )));
                    return lines.into_iter().map(|l| (l, false)).collect();
                };
                let branch = git.branch.as_deref().unwrap_or("HEAD");
                let mut header = vec![Span::styled(format!("Branch: {branch}"), accent)];
                if git.ahead > 0 {
                    header.push(Span::styled(format!(" ↑{}", git.ahead), success));
                }
                if git.behind > 0 {
                    header.push(Span::styled(format!(" ↓{}", git.behind), warning));
                }
                if git.stashes > 0 {
                    header.push(Span::styled(format!(" stash:{}", git.stashes), muted));
                }
                lines.push(Line::from(header));
                if git.is_clean() {
                    lines.push(Line::from(Span::styled("Working tree clean", success)));
                } else {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "staged {} · modified {} · untracked {}{}",
                            git.staged,
                            git.modified,
                            git.untracked,
                            if git.conflicted > 0 {
                                format!(" · conflicts {}", git.conflicted)
                            } else {
                                String::new()
                            }
                        ),
                        muted,
                    )));
                    for change in &git.changed_files {
                        let badge_style = if change.status == "??" {
                            muted
                        } else if change.status.contains('U') {
                            error
                        } else if !change.status.starts_with('.') {
                            success
                        } else {
                            warning
                        };
                        lines.push(Line::from(vec![
                            Span::styled(format!(" {} ", change.status), badge_style),
                            Span::styled(change.path.clone(), text),
                        ]));
                    }
                }
                lines
            }
            StarlineSegment::Queue => {
                let mut lines = Vec::new();
                let (queued_steering, queued_follow_up) = runtime.pending_messages();
                if queued_steering.is_empty() && queued_follow_up.is_empty() {
                    lines.push(Line::from(Span::styled(
                        "No steering or follow-up messages queued",
                        muted,
                    )));
                    return lines.into_iter().map(|l| (l, false)).collect();
                }
                if !queued_steering.is_empty() {
                    lines.push(Line::from(Span::styled(
                        format!("Steering ({}):", queued_steering.len()),
                        accent,
                    )));
                    for (idx, msg) in queued_steering.iter().enumerate() {
                        lines.push(Line::from(Span::styled(
                            format!("  {}. {}", idx + 1, one_line_preview(msg, 46)),
                            text,
                        )));
                    }
                }
                if !queued_follow_up.is_empty() {
                    lines.push(Line::from(Span::styled(
                        format!("Follow-up ({}):", queued_follow_up.len()),
                        warning,
                    )));
                    for (idx, msg) in queued_follow_up.iter().enumerate() {
                        lines.push(Line::from(Span::styled(
                            format!("  {}. {}", idx + 1, one_line_preview(msg, 46)),
                            text,
                        )));
                    }
                }
                lines
            }
            StarlineSegment::Subagents => {
                let mut lines = Vec::new();
                let rows = self.ui_state.subagents_snapshot();
                if rows.is_empty() {
                    lines.push(Line::from(Span::styled(
                        "No active or recent subagent activities",
                        muted,
                    )));
                    return lines.into_iter().map(|l| (l, false)).collect();
                }
                for row in &rows {
                    let (icon, style) = match row.status {
                        ActivityStatus::Running
                        | ActivityStatus::Starting
                        | ActivityStatus::Interrupting => ("●", accent),
                        ActivityStatus::Queued => ("○", muted),
                        ActivityStatus::Completed => ("✓", success),
                        ActivityStatus::Failed | ActivityStatus::TimedOut => ("✗", error),
                        ActivityStatus::Interrupted => ("!", warning),
                    };
                    let elapsed = row
                        .elapsed_secs
                        .map(|s| format!(" {s}s"))
                        .unwrap_or_default();
                    lines.push(Line::from(vec![
                        Span::styled(format!("{icon} "), style),
                        Span::styled(row.label.clone(), text),
                        Span::styled(format!(" [{}]{elapsed}", row.kind), dim),
                    ]));
                }
                lines
            }
            StarlineSegment::Tps => {
                let mut lines = Vec::new();
                let last = snap.last_tps;
                let avg = snap.average_tps();
                let last_dur = snap.last_turn_duration_ms;
                let samples = &snap.tps_samples;
                if samples.is_empty() && last.is_none() {
                    lines.push(Line::from(Span::styled(
                        "No completed assistant turns measured yet",
                        muted,
                    )));
                    return lines.into_iter().map(|l| (l, false)).collect();
                }
                let mut summary = Vec::new();
                if let Some(v) = last {
                    summary.push(format!("last {v:.1} tok/s"));
                }
                if let Some(v) = avg {
                    summary.push(format!("avg {v:.1} tok/s"));
                }
                if let Some(ms) = last_dur {
                    summary.push(format!("{:.1}s", ms as f64 / 1000.0));
                }
                lines.push(Line::from(Span::styled(summary.join(" · "), accent)));
                if !samples.is_empty() {
                    let max_tps = samples.iter().map(|s| s.tps).fold(1.0_f64, f64::max);
                    for (idx, sample) in samples.iter().rev().take(8).enumerate() {
                        let bar_len = ((sample.tps / max_tps) * 14.0).round() as usize;
                        let bar = "▇".repeat(bar_len.clamp(1, 14));
                        let ctx = sample
                            .context_pct
                            .map(|p| format!(" @{p:.0}%"))
                            .unwrap_or_default();
                        lines.push(Line::from(vec![
                            Span::styled(format!(" #{:<2} ", samples.len() - idx), dim),
                            Span::styled(format!("{bar:<14}"), success),
                            Span::styled(
                                format!(
                                    " {:>5.1} t/s ({} tok){ctx}",
                                    sample.tps, sample.output_tokens
                                ),
                                text,
                            ),
                        ]));
                    }
                }
                lines
            }
            other => vec![Line::from(Span::styled(
                format!("No popover view for `{}`", other.as_str()),
                muted,
            ))],
        };
        plain.into_iter().map(|line| (line, false)).collect()
    }
}

fn build_picker_rows(ui_state: &StarlineUiState, segment: StarlineSegment) -> Vec<PickerRow> {
    let runtime = ui_state.runtime();
    match segment {
        StarlineSegment::Model => {
            let picker = runtime.model_choices();
            let mut rows = Vec::new();
            if picker.choices.is_empty() {
                rows.push(PickerRow {
                    text: "No models available.".to_string(),
                    secondary: None,
                    action: None,
                    current: false,
                    is_command_hint: false,
                });
            } else {
                for choice in picker.choices {
                    let mut secondary = format!("· {}", choice.provider);
                    if let Some(level) = choice.thinking_level {
                        secondary.push_str(&format!(" ({})", level.as_str()));
                    }
                    let action = if choice.current {
                        PopoverAction::NoOp
                    } else if let Some(level) = choice.thinking_level {
                        PopoverAction::RunCommands(vec![
                            format!("/model {}/{}", choice.provider, choice.id),
                            format!("/thinking {}", level.as_str()),
                        ])
                    } else {
                        PopoverAction::RunCommand(format!(
                            "/model {}/{}",
                            choice.provider, choice.id
                        ))
                    };
                    rows.push(PickerRow {
                        text: choice.id,
                        secondary: Some(secondary),
                        action: Some(action),
                        current: choice.current,
                        is_command_hint: false,
                    });
                }
            }
            let more_label = if picker.more > 0 {
                format!("+{} more — open /model", picker.more)
            } else {
                "Open full /model selector".to_string()
            };
            rows.push(PickerRow {
                text: more_label,
                secondary: None,
                action: Some(PopoverAction::RunCommand("/model".to_string())),
                current: false,
                is_command_hint: true,
            });
            rows
        }
        StarlineSegment::Thinking => {
            let picker = runtime.thinking_choices();
            if !picker.reasoning_supported || picker.levels.is_empty() {
                return vec![PickerRow {
                    text: "This model does not support thinking levels.".to_string(),
                    secondary: None,
                    action: None,
                    current: false,
                    is_command_hint: false,
                }];
            }
            picker
                .levels
                .into_iter()
                .map(|level| {
                    let is_cur = picker.current == Some(level);
                    let action = if is_cur {
                        PopoverAction::NoOp
                    } else {
                        PopoverAction::RunCommand(format!("/thinking {}", level.as_str()))
                    };
                    PickerRow {
                        text: level.as_str().to_string(),
                        secondary: None,
                        action: Some(action),
                        current: is_cur,
                        is_command_hint: false,
                    }
                })
                .collect()
        }
        StarlineSegment::Tree => {
            let picker = runtime.tree_choices();
            let mut rows = Vec::new();
            if picker.choices.is_empty() {
                rows.push(PickerRow {
                    text: "No entries in current session.".to_string(),
                    secondary: None,
                    action: None,
                    current: false,
                    is_command_hint: false,
                });
                rows.push(PickerRow {
                    text: "Open /resume to pick a session".to_string(),
                    secondary: None,
                    action: Some(PopoverAction::RunCommand("/resume".to_string())),
                    current: false,
                    is_command_hint: true,
                });
                return rows;
            }
            for choice in picker.choices {
                let indent = "  ".repeat(choice.depth.min(4));
                let preview = truncate_width(&choice.preview, 36);
                let text = format!("{indent}{preview}");
                let secondary = match choice.label {
                    Some(lbl) => Some(format!("[{lbl}] · {}", choice.role)),
                    None => Some(format!("· {}", choice.role)),
                };
                let action = if choice.current {
                    PopoverAction::NoOp
                } else {
                    PopoverAction::RunCommand(format!("/starline tree goto {}", choice.id))
                };
                rows.push(PickerRow {
                    text,
                    secondary,
                    action: Some(action),
                    current: choice.current,
                    is_command_hint: false,
                });
            }
            let more_label = if picker.more > 0 {
                format!("+{} earlier — open full /tree", picker.more)
            } else {
                "Open full /tree navigator".to_string()
            };
            rows.push(PickerRow {
                text: more_label,
                secondary: None,
                action: Some(PopoverAction::RunCommand("/tree".to_string())),
                current: false,
                is_command_hint: true,
            });
            rows
        }
        _ => Vec::new(),
    }
}

fn initial_picker_selection(rows: &[PickerRow]) -> Option<usize> {
    rows.iter()
        .position(|r| r.current && r.action.is_some())
        .or_else(|| rows.iter().position(|r| r.action.is_some()))
}

fn build_context_grid_lines(
    breakdown: &StarlineContextBreakdown,
    snap: &crate::runtime_state::StarlineSessionSnapshot,
    host: &dyn TuiHost,
    use_nerd: bool,
    inner_w: usize,
) -> Vec<Line<'static>> {
    let theme = host.theme();
    let text = theme.fg(ThemeToken::Text);
    let muted = theme.fg(ThemeToken::Muted);
    let dim = theme.fg(ThemeToken::Dim);

    let cells = breakdown.build_grid();
    let entries = breakdown.non_zero_entries();

    let grid_visual_w = GRID_COLUMNS * 2;
    let gap = if inner_w >= 58 { "   " } else { "  " };
    let right_budget = inner_w.saturating_sub(1 + grid_visual_w + gap.len());
    let has_window = breakdown.context_window.is_some_and(|w| w > 0);
    // Reserve: icon(1) + sp(1) + sp(1) + tokens(6) + optional(sp(1) + pct(5))
    let fixed_cols = if has_window { 15 } else { 9 };
    let max_label = entries
        .iter()
        .map(|entry| UnicodeWidthStr::width(entry.id.label()))
        .max()
        .unwrap_or(8);
    let label_w = max_label.clamp(8, right_budget.saturating_sub(fixed_cols).max(8));

    let row_count = GRID_ROWS.max(entries.len());
    let mut lines = Vec::with_capacity(row_count + 4);

    for row_idx in 0..row_count {
        let mut spans: Vec<Span<'static>> = Vec::with_capacity(GRID_COLUMNS + 6);
        spans.push(Span::raw(" "));
        if row_idx < GRID_ROWS {
            let start = row_idx * GRID_COLUMNS;
            for cell in &cells[start..start + GRID_COLUMNS] {
                spans.push(Span::styled(
                    format!("{} ", cell.icon(use_nerd)),
                    theme.fg(cell.theme_token()),
                ));
            }
        } else {
            spans.push(Span::raw(" ".repeat(grid_visual_w)));
        }
        if let Some(entry) = entries.get(row_idx) {
            spans.push(Span::raw(gap));
            let icon = entry.id.icon(use_nerd);
            let label = pad_display_right(&truncate_width(entry.id.label(), label_w), label_w);
            let tokens = format!("{:>6}", format_compact_tokens(entry.tokens));
            let pct = format_share_percent(entry.tokens, breakdown.context_window);
            spans.push(Span::styled(
                format!("{icon} "),
                theme.fg(entry.id.theme_token()),
            ));
            spans.push(Span::styled(label, muted));
            spans.push(Span::styled(format!(" {tokens}"), text));
            if !pct.is_empty() {
                spans.push(Span::styled(format!(" {pct:>5}"), dim));
            }
        }
        lines.push(Line::from(spans));
    }

    // Blank separator + summary notes matching pi-starline's context-breakdown.ts
    lines.push(Line::default());
    let note = format_breakdown_note(breakdown, format_compact_tokens);
    lines.push(Line::from(Span::styled(format!(" {note}"), text)));

    if snap.usage.total_tokens > 0
        || snap.usage.cost.total > 0.0
        || snap.latest_cache_hit_rate.is_some()
    {
        let cache_part = snap
            .latest_cache_hit_rate
            .map(|r| format!(" · cache {r:.0}%"))
            .unwrap_or_default();
        lines.push(Line::from(Span::styled(
            format!(
                " Session: ↑{} ↓{} · ${:.3}{cache_part}",
                format_compact_tokens(snap.usage.input),
                format_compact_tokens(snap.usage.output),
                snap.usage.cost.total
            ),
            dim,
        )));
    }
    if breakdown.undeclared_mcp_tools > 0 {
        let n = breakdown.undeclared_mcp_tools;
        lines.push(Line::from(Span::styled(
            format!(
                " {n} MCP tool{} deferred (not loaded in schema)",
                if n == 1 { "" } else { "s" }
            ),
            dim,
        )));
    }

    lines
}

fn pad_display_right(text: &str, width: usize) -> String {
    let vis = UnicodeWidthStr::width(text);
    if vis >= width {
        text.to_string()
    } else {
        format!("{text}{}", " ".repeat(width - vis))
    }
}

impl Drop for PillPopoverOverlay {
    fn drop(&mut self) {
        self.ui_state.end_popover(self.segment, self.popover_id);
    }
}

impl TuiOverlay for PillPopoverOverlay {
    type Output = ();

    fn title(&self) -> &str {
        self.segment.label()
    }

    fn placement(&self) -> TuiOverlayPlacement {
        let (max_width, max_height) = match self.segment {
            StarlineSegment::Context => {
                let extra = self
                    .ui_state
                    .runtime()
                    .context_breakdown()
                    .is_some_and(|b| b.undeclared_mcp_tools > 0);
                (66, if extra { 15 } else { 14 })
            }
            StarlineSegment::Model => {
                let count = build_picker_rows(&self.ui_state, self.segment).len();
                let h = (count as u16).saturating_add(2).clamp(5, 14);
                (58, h)
            }
            StarlineSegment::Thinking => {
                let count = build_picker_rows(&self.ui_state, self.segment).len();
                let h = (count as u16).saturating_add(2).clamp(4, 10);
                (34, h)
            }
            StarlineSegment::Tree => {
                let count = build_picker_rows(&self.ui_state, self.segment).len();
                let h = (count as u16).saturating_add(2).clamp(4, 14);
                (62, h)
            }
            _ => (56, 14),
        };
        TuiOverlayPlacement::Popover {
            anchor_x: self.anchor_x,
            anchor_y: self.anchor_y,
            max_width,
            max_height,
            dismiss_on_outside_click: true,
        }
    }

    fn desired_height(&self, _width: u16, max_height: u16) -> u16 {
        let wanted = match self.segment {
            StarlineSegment::Context => 14,
            StarlineSegment::Model | StarlineSegment::Thinking | StarlineSegment::Tree => {
                let count = build_picker_rows(&self.ui_state, self.segment).len();
                (count as u16).saturating_add(2).clamp(4, 14)
            }
            _ => 12,
        };
        wanted.min(max_height).max(4.min(max_height))
    }

    fn render(&self, area: Rect, buf: &mut Buffer, host: &dyn TuiHost) {
        if area.width < 6 || area.height < 3 {
            return;
        }
        let theme = host.theme();
        let border_style = theme.fg(self.border_token());
        let title_style = theme.fg(ThemeToken::Accent).add_modifier(Modifier::BOLD);
        let bg = theme
            .resolve_color("customMessageBg")
            .unwrap_or(Color::Reset);
        let selected_bg = theme
            .bg(ThemeBgToken::SelectedBg)
            .unwrap_or(Color::DarkGray);
        let fill_style = Style::default().bg(bg);

        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                buf[(x, y)].set_symbol(" ").set_style(fill_style);
            }
        }

        let inner_w = usize::from(area.width.saturating_sub(2));
        let title_text = format!(" {} ", self.display_title());
        let title_w = UnicodeWidthStr::width(title_text.as_str());
        let right_rule = inner_w.saturating_sub(title_w.saturating_add(1));

        // Top border: ╭─ Title ───────╮
        let top_line = Line::from(vec![
            Span::styled("╭─", border_style.bg(bg)),
            Span::styled(truncate_width(&title_text, inner_w), title_style.bg(bg)),
            Span::styled(format!("{}╮", "─".repeat(right_rule)), border_style.bg(bg)),
        ]);
        paint_line(buf, area.x, area.y, area.width, &top_line);

        // Content rows
        let lines = self.build_lines(host, inner_w);
        let body_rows = usize::from(area.height.saturating_sub(2));
        self.last_body_rows.set(body_rows.max(1));
        let max_scroll = lines.len().saturating_sub(body_rows);
        let start = self.scroll.min(max_scroll);

        for row_idx in 0..body_rows {
            let y = area.y + 1 + row_idx as u16;
            buf.set_string(area.x, y, "│", border_style.bg(bg));
            buf.set_string(area.right() - 1, y, "│", border_style.bg(bg));
            if let Some((line, is_selected)) = lines.get(start + row_idx) {
                let inner_x = area.x + 1;
                let content_w = area.width.saturating_sub(2);
                let row_bg = if *is_selected { selected_bg } else { bg };
                if *is_selected {
                    let hi = Style::default().bg(selected_bg);
                    for x in inner_x..inner_x + content_w {
                        buf[(x, y)].set_symbol(" ").set_style(hi);
                    }
                }
                paint_line_with_bg(buf, inner_x, y, content_w, line, row_bg);
            }
        }

        // Bottom border: ╰── hint ──╯
        let is_picker = matches!(
            self.segment,
            StarlineSegment::Model | StarlineSegment::Thinking | StarlineSegment::Tree
        );
        let close_hint = if is_picker {
            " ↑/↓ enter · click · esc "
        } else if max_scroll > 0 {
            " ↑/↓ scroll · esc "
        } else {
            " esc to close "
        };
        let hint_w = UnicodeWidthStr::width(close_hint);
        let bottom_line = if inner_w >= hint_w + 2 {
            let left = inner_w - hint_w - 1;
            Line::from(vec![
                Span::styled(format!("╰{}", "─".repeat(left)), border_style.bg(bg)),
                Span::styled(close_hint, theme.fg(ThemeToken::Dim).bg(bg)),
                Span::styled("─╯", border_style.bg(bg)),
            ])
        } else {
            Line::from(Span::styled(
                format!("╰{}╯", "─".repeat(inner_w)),
                border_style.bg(bg),
            ))
        };
        paint_line(buf, area.x, area.bottom() - 1, area.width, &bottom_line);
    }

    fn handle_key(&mut self, key: TuiKeyEvent) -> TuiOverlayUpdate<Self::Output> {
        let picker = build_picker_rows(&self.ui_state, self.segment);
        let selectable: Vec<usize> = picker
            .iter()
            .enumerate()
            .filter_map(|(idx, row)| row.action.as_ref().map(|_| idx))
            .collect();

        if !selectable.is_empty() {
            match key.code {
                TuiKeyCode::Esc | TuiKeyCode::Char('q') => TuiOverlayUpdate::Complete(()),
                TuiKeyCode::Up | TuiKeyCode::Char('k') => {
                    let next = match self
                        .selected
                        .and_then(|sel| selectable.iter().position(|&i| i == sel))
                    {
                        Some(pos) => selectable[(pos + selectable.len() - 1) % selectable.len()],
                        None => *selectable.last().unwrap_or(&0),
                    };
                    self.selected = Some(next);
                    if next < self.scroll {
                        self.scroll = next;
                    }
                    let visible = self.last_body_rows.get().max(1);
                    if next >= self.scroll + visible {
                        self.scroll = next + 1 - visible;
                    }
                    TuiOverlayUpdate::Handled
                }
                TuiKeyCode::Down | TuiKeyCode::Char('j') => {
                    let next = match self
                        .selected
                        .and_then(|sel| selectable.iter().position(|&i| i == sel))
                    {
                        Some(pos) => selectable[(pos + 1) % selectable.len()],
                        None => selectable[0],
                    };
                    self.selected = Some(next);
                    if next < self.scroll {
                        self.scroll = next;
                    }
                    let visible = self.last_body_rows.get().max(1);
                    if next >= self.scroll + visible {
                        self.scroll = next + 1 - visible;
                    }
                    TuiOverlayUpdate::Handled
                }
                TuiKeyCode::Enter => {
                    if let Some(sel) = self.selected
                        && let Some(row) = picker.get(sel)
                        && let Some(action) = row.action.clone()
                    {
                        return self.execute_action(action);
                    }
                    TuiOverlayUpdate::Complete(())
                }
                _ => TuiOverlayUpdate::Ignored,
            }
        } else {
            match key.code {
                TuiKeyCode::Esc | TuiKeyCode::Char('q') | TuiKeyCode::Enter => {
                    TuiOverlayUpdate::Complete(())
                }
                TuiKeyCode::Up | TuiKeyCode::Char('k') => {
                    self.scroll = self.scroll.saturating_sub(1);
                    TuiOverlayUpdate::Handled
                }
                TuiKeyCode::Down | TuiKeyCode::Char('j') => {
                    self.scroll = self.scroll.saturating_add(1);
                    TuiOverlayUpdate::Handled
                }
                _ => TuiOverlayUpdate::Ignored,
            }
        }
    }

    fn handle_mouse(&mut self, mouse: TuiMouseEvent, area: Rect) -> TuiOverlayUpdate<Self::Output> {
        let picker = build_picker_rows(&self.ui_state, self.segment);
        let body_rows = usize::from(area.height.saturating_sub(2));
        let row_at = |y: i32| -> Option<usize> {
            let local_y = u16::try_from(y).ok()?;
            if body_rows == 0 || local_y < 1 || local_y >= area.height.saturating_sub(1) {
                return None;
            }
            Some(self.scroll + usize::from(local_y - 1))
        };

        match mouse.kind {
            TuiMouseEventKind::Wheel => {
                if let Some(delta) = mouse.wheel_delta {
                    if delta < 0 {
                        self.scroll = self.scroll.saturating_sub(1);
                    } else if delta > 0 {
                        let max_scroll = if !picker.is_empty() {
                            picker.len().saturating_sub(body_rows.max(1))
                        } else {
                            usize::MAX
                        };
                        self.scroll = self.scroll.saturating_add(1).min(max_scroll);
                    }
                    return TuiOverlayUpdate::Handled;
                }
                TuiOverlayUpdate::Ignored
            }
            TuiMouseEventKind::Move => {
                if !picker.is_empty()
                    && let Some(idx) = row_at(mouse.y)
                    && let Some(row) = picker.get(idx)
                    && row.action.is_some()
                {
                    self.selected = Some(idx);
                    return TuiOverlayUpdate::Handled;
                }
                TuiOverlayUpdate::Ignored
            }
            TuiMouseEventKind::Press if mouse.button == TuiMouseButton::Left => {
                if !picker.is_empty()
                    && let Some(idx) = row_at(mouse.y)
                    && let Some(row) = picker.get(idx)
                    && let Some(action) = row.action.clone()
                {
                    self.selected = Some(idx);
                    return self.execute_action(action);
                }
                TuiOverlayUpdate::Effect(TuiEffect::Handled)
            }
            TuiMouseEventKind::Press => TuiOverlayUpdate::Effect(TuiEffect::Handled),
            _ => TuiOverlayUpdate::Ignored,
        }
    }
}

fn one_line_preview(raw: &str, max_width: usize) -> String {
    let compact: String = raw
        .chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect();
    truncate_width(compact.trim(), max_width)
}

fn truncate_width(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let budget = max_width.saturating_sub(1);
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    if max_width >= 1 {
        out.push('…');
    }
    out
}

fn paint_line(buf: &mut Buffer, x: u16, y: u16, width: u16, line: &Line<'_>) {
    paint_line_with_bg(buf, x, y, width, line, Color::Reset);
}

fn paint_line_with_bg(buf: &mut Buffer, x: u16, y: u16, width: u16, line: &Line<'_>, bg: Color) {
    let mut col = x;
    let right = x.saturating_add(width).min(buf.area.right());
    if y >= buf.area.bottom() {
        return;
    }
    for span in &line.spans {
        if col >= right {
            break;
        }
        let style = if bg != Color::Reset && span.style.bg.is_none() {
            span.style.bg(bg)
        } else {
            span.style
        };
        let remaining = usize::from(right.saturating_sub(col));
        let text = truncate_width(span.content.as_ref(), remaining);
        let drawn_w = u16::try_from(UnicodeWidthStr::width(text.as_str())).unwrap_or(0);
        if drawn_w > 0 {
            buf.set_string(col, y, &text, style);
            col = col.saturating_add(drawn_w);
        }
    }
}
