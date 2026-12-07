//! Starship-style clickable pill [`TuiRegionWidget`] footer and optional [`TuiEditorHint`].

use std::path::Path;
use std::sync::Arc;

use pi_core::AbortHandle;
use pi_plugin::ratatui::buffer::Buffer;
use pi_plugin::ratatui::layout::Rect;
use pi_plugin::ratatui::style::{Color, Modifier, Style};
use pi_plugin::ratatui::{
    ThemeToken, TuiCursor, TuiEditorHint, TuiEffect, TuiHost, TuiLayoutEnv, TuiLifecycleEvent,
    TuiMouseButton, TuiMouseEvent, TuiMouseEventKind, TuiRegionPlacement, TuiRegionWidget,
    TuiTheme,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::config::{StarlineConfig, StarlineIconMode, StarlineSegment};
use crate::runtime_state::StarlineSessionSnapshot;

use super::overlays::PillPopoverOverlay;
use super::state::{PillHitBox, StarlineUiState, SubagentRow};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Formats token counts compactly (`842`, `4.2k`, `128k`, `1.4M`).
pub(crate) fn format_compact_tokens(count: u64) -> String {
    if count < 1_000 {
        count.to_string()
    } else if count < 10_000 {
        let tenths = (count as f64 / 100.0).round() / 10.0;
        format!("{tenths:.1}k")
    } else if count < 1_000_000 {
        format!("{}k", (count as f64 / 1_000.0).round() as u64)
    } else {
        let tenths = (count as f64 / 100_000.0).round() / 10.0;
        format!("{tenths:.1}M")
    }
}

fn format_elapsed(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h{:02}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

fn compact_cwd(cwd: &str) -> String {
    let path = Path::new(cwd);
    let mut parts: Vec<&str> = path
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .filter(|s| !s.is_empty() && *s != "/")
        .collect();
    if parts.len() > 2 {
        parts = parts[parts.len() - 2..].to_vec();
        format!("…/{}", parts.join("/"))
    } else if parts.is_empty() {
        cwd.to_string()
    } else {
        parts.join("/")
    }
}

#[derive(Debug, Clone)]
struct RenderedPill {
    segment: StarlineSegment,
    text: String,
    accent: Color,
    clickable: bool,
    priority: u8,
}

/// Interactive Starship-style pill bar registered at [`TuiRegionPlacement::Footer`].
pub(crate) struct StarlineFooterRegion {
    ui_state: Arc<StarlineUiState>,
}

impl StarlineFooterRegion {
    pub(crate) fn new(ui_state: Arc<StarlineUiState>) -> Self {
        Self { ui_state }
    }

    fn build_pills(
        &self,
        cfg: &StarlineConfig,
        env: &TuiLayoutEnv<'_>,
        snap: &StarlineSessionSnapshot,
        host: &dyn TuiHost,
        use_nerd: bool,
    ) -> Vec<RenderedPill> {
        let theme = host.theme();
        let runtime = self.ui_state.runtime();
        let mut pills = Vec::new();
        let activities = env.activities.all();
        let active_subagents: Vec<&pi_plugin::ActivitySnapshot> = activities
            .iter()
            .copied()
            .filter(|a| a.status.is_in_flight())
            .collect();

        // Capture subagent snapshot for popovers.
        let subagent_rows: Vec<SubagentRow> = activities
            .iter()
            .map(|a| {
                let label = a
                    .status_bar_label
                    .clone()
                    .or_else(|| a.status_bar_compact_label.clone())
                    .unwrap_or_else(|| a.id.to_string());
                let elapsed_secs = a.started_at_ms.and_then(|start| {
                    let now_u64 = u64::try_from(env.now_ms.max(0)).ok()?;
                    Some(now_u64.saturating_sub(start) / 1000)
                });
                SubagentRow {
                    kind: a.kind.clone(),
                    label,
                    status: a.status,
                    elapsed_secs,
                }
            })
            .collect();
        self.ui_state.update_subagents_snapshot(subagent_rows);

        let git_snap = runtime.probes().git_snapshot();
        let runtime_snap = runtime.probes().runtime_snapshot();
        let (queued_steering, queued_follow_up) = runtime.pending_messages();
        let extension_statuses = host.extension_statuses();

        let active_model = if !env.active_model.is_empty() {
            env.active_model
        } else {
            snap.model.as_str()
        };

        for &segment in &cfg.segments {
            match segment {
                StarlineSegment::Model => {
                    let icon = if env.is_running {
                        SPINNER[env.animation_frame % SPINNER.len()]
                    } else if use_nerd {
                        "󰚩"
                    } else {
                        "*"
                    };
                    let mut text = if active_model.is_empty() {
                        "model".to_string()
                    } else {
                        format!("{icon} {active_model}")
                    };
                    if env.is_running
                        && let Some(started_ms) = snap.working_started_at_ms
                    {
                        let secs = env.now_ms.saturating_sub(started_ms).max(0) as u64 / 1000;
                        text.push_str(&format!(" {}", format_elapsed(secs)));
                    } else if !env.is_running
                        && !cfg.has_segment(StarlineSegment::Duration)
                        && let Some(dur_ms) = snap.last_turn_duration_ms
                        && dur_ms >= 1000
                    {
                        text.push_str(&format!(" {}", format_elapsed(dur_ms / 1000)));
                    }
                    let accent = resolve_segment_color(cfg, segment, theme, ThemeToken::Accent);
                    pills.push(RenderedPill {
                        segment,
                        text,
                        accent,
                        clickable: true,
                        priority: segment.drop_priority(),
                    });
                }
                StarlineSegment::Thinking => {
                    let level = snap.thinking.trim();
                    if !level.is_empty() && level != "off" {
                        let icon = if use_nerd { "󰔟 " } else { "~ " };
                        let token = match level {
                            "minimal" => ThemeToken::ThinkingMinimal,
                            "low" => ThemeToken::ThinkingLow,
                            "medium" => ThemeToken::ThinkingMedium,
                            "high" => ThemeToken::ThinkingHigh,
                            "xhigh" => ThemeToken::ThinkingXhigh,
                            "max" => ThemeToken::ThinkingMax,
                            _ => ThemeToken::ThinkingMedium,
                        };
                        let accent = resolve_segment_color(cfg, segment, theme, token);
                        pills.push(RenderedPill {
                            segment,
                            text: format!("{icon}{level}"),
                            accent,
                            clickable: true,
                            priority: segment.drop_priority(),
                        });
                    }
                }
                StarlineSegment::Cwd => {
                    let dir = compact_cwd(env.cwd);
                    let icon = if use_nerd { "󰉋 " } else { "" };
                    let preset = snap
                        .workspace_preset
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|p| format!(" [{p}]"))
                        .unwrap_or_default();
                    let accent = resolve_segment_color(cfg, segment, theme, ThemeToken::MdHeading);
                    pills.push(RenderedPill {
                        segment,
                        text: format!("{icon}{dir}{preset}"),
                        accent,
                        clickable: false,
                        priority: segment.drop_priority(),
                    });
                }
                StarlineSegment::Git => {
                    let fast_branch = runtime.fast_git_branch(env.cwd);
                    let branch = git_snap
                        .as_ref()
                        .and_then(|s| s.branch.as_deref())
                        .or(fast_branch.as_deref())
                        .filter(|b| !b.is_empty());
                    if let Some(branch) = branch {
                        let icon = if use_nerd { "󰘬 " } else { "git:" };
                        let mut text = format!("{icon}{branch}");
                        let mut dirty = false;
                        if let Some(git) = &git_snap {
                            let dirty_n = git.dirty_count();
                            if dirty_n > 0 {
                                dirty = true;
                                text.push_str(&format!(" *{dirty_n}"));
                            }
                            if git.ahead > 0 {
                                text.push_str(&format!(" ↑{}", git.ahead));
                            }
                            if git.behind > 0 {
                                text.push_str(&format!(" ↓{}", git.behind));
                            }
                            if git.stashes > 0 {
                                text.push_str(&format!(" ≡{}", git.stashes));
                            }
                        }
                        let default_token = if dirty {
                            ThemeToken::Warning
                        } else {
                            ThemeToken::Success
                        };
                        let accent = resolve_segment_color(cfg, segment, theme, default_token);
                        pills.push(RenderedPill {
                            segment,
                            text,
                            accent,
                            clickable: true,
                            priority: segment.drop_priority(),
                        });
                    }
                }
                StarlineSegment::Runtime => {
                    if let Some(rt) = &runtime_snap {
                        let icon = if use_nerd {
                            match rt.kind {
                                "rust" => " ",
                                "node" => " ",
                                "bun" => " ",
                                "python" => " ",
                                "go" => " ",
                                "deno" => " ",
                                _ => "⚙ ",
                            }
                        } else {
                            ""
                        };
                        let text = match rt.version.as_deref() {
                            Some(ver) => format!("{icon}{} {ver}", rt.kind),
                            None => format!("{icon}{}", rt.kind),
                        };
                        let accent =
                            resolve_segment_color(cfg, segment, theme, ThemeToken::SyntaxType);
                        pills.push(RenderedPill {
                            segment,
                            text,
                            accent,
                            clickable: false,
                            priority: segment.drop_priority(),
                        });
                    }
                }
                StarlineSegment::Context => {
                    let icon = if use_nerd { "󰊚 " } else { "ctx " };
                    let (text, default_token) = if snap.is_compacting {
                        ("ctx compacting…".to_string(), ThemeToken::Warning)
                    } else if let (Some(tokens), Some(window)) =
                        (snap.context_tokens, snap.context_window)
                        && window > 0
                    {
                        let pct = (tokens as f64 / window as f64 * 100.0).min(999.0);
                        let token = if pct >= 85.0 {
                            ThemeToken::Error
                        } else if pct >= 65.0 {
                            ThemeToken::Warning
                        } else {
                            ThemeToken::Success
                        };
                        (format!("{icon}{pct:.0}%"), token)
                    } else if let Some(breakdown) = runtime.context_breakdown()
                        && breakdown.total > 0
                        && let Some(pct) = breakdown.percent()
                    {
                        let pct = pct.min(999.0);
                        let prefix = if breakdown.measured.is_none() {
                            "~"
                        } else {
                            ""
                        };
                        let token = if pct >= 85.0 {
                            ThemeToken::Error
                        } else if pct >= 65.0 {
                            ThemeToken::Warning
                        } else {
                            ThemeToken::Success
                        };
                        (format!("{icon}{prefix}{pct:.0}%"), token)
                    } else {
                        (format!("{icon}--"), ThemeToken::Muted)
                    };
                    let accent = resolve_segment_color(cfg, segment, theme, default_token);
                    pills.push(RenderedPill {
                        segment,
                        text,
                        accent,
                        clickable: true,
                        priority: segment.drop_priority(),
                    });
                }
                StarlineSegment::Cost => {
                    if snap.usage.cost.total > 0.0 || snap.usage.total_tokens > 0 {
                        let mut text = if snap.usage.cost.total > 0.0 {
                            format!("${:.3}", snap.usage.cost.total)
                        } else {
                            format!(
                                "↑{} ↓{}",
                                format_compact_tokens(snap.usage.input),
                                format_compact_tokens(snap.usage.output)
                            )
                        };
                        if let Some(rate) = snap.latest_cache_hit_rate
                            && (snap.usage.cache_read > 0 || snap.usage.cache_write > 0)
                        {
                            text.push_str(&format!(" · {rate:.0}%"));
                        }
                        let accent = resolve_segment_color(cfg, segment, theme, ThemeToken::Muted);
                        pills.push(RenderedPill {
                            segment,
                            text,
                            accent,
                            clickable: false,
                            priority: segment.drop_priority(),
                        });
                    }
                }
                StarlineSegment::Queue => {
                    let count = queued_steering.len() + queued_follow_up.len();
                    if count > 0 {
                        let icon = if use_nerd { "󰇘 " } else { "Q:" };
                        let accent =
                            resolve_segment_color(cfg, segment, theme, ThemeToken::Warning);
                        pills.push(RenderedPill {
                            segment,
                            text: format!("{icon}{count} queued"),
                            accent,
                            clickable: true,
                            priority: segment.drop_priority(),
                        });
                    }
                }
                StarlineSegment::Subagents => {
                    if !active_subagents.is_empty() {
                        let icon = if use_nerd { "󱜙 " } else { "agents:" };
                        let accent =
                            resolve_segment_color(cfg, segment, theme, ThemeToken::BorderAccent);
                        pills.push(RenderedPill {
                            segment,
                            text: format!("{icon}{}", active_subagents.len()),
                            accent,
                            clickable: true,
                            priority: segment.drop_priority(),
                        });
                    }
                }
                StarlineSegment::Tps => {
                    if let Some(tps) = snap.last_tps {
                        let icon = if use_nerd { "󰓅 " } else { "" };
                        let accent =
                            resolve_segment_color(cfg, segment, theme, ThemeToken::SyntaxNumber);
                        pills.push(RenderedPill {
                            segment,
                            text: format!("{icon}{tps:.0} t/s"),
                            accent,
                            clickable: true,
                            priority: segment.drop_priority(),
                        });
                    }
                }
                StarlineSegment::Tree => {
                    let icon = if use_nerd { "󰙅" } else { "tree" };
                    let text = match snap.session_name.as_deref().filter(|s| !s.is_empty()) {
                        Some(name) => format!("{icon} {}", truncate_width(name, 16)),
                        None => icon.to_string(),
                    };
                    let accent = resolve_segment_color(cfg, segment, theme, ThemeToken::Muted);
                    pills.push(RenderedPill {
                        segment,
                        text,
                        accent,
                        clickable: true,
                        priority: segment.drop_priority(),
                    });
                }
                StarlineSegment::Session => {
                    if let Some(name) = snap.session_name.as_deref().filter(|s| !s.is_empty()) {
                        let accent = resolve_segment_color(
                            cfg,
                            segment,
                            theme,
                            ThemeToken::CustomMessageLabel,
                        );
                        pills.push(RenderedPill {
                            segment,
                            text: truncate_width(name, 18),
                            accent,
                            clickable: true,
                            priority: segment.drop_priority(),
                        });
                    }
                }
                StarlineSegment::Duration => {
                    if let Some(dur_ms) = snap.last_turn_duration_ms
                        && dur_ms >= 500
                    {
                        let accent = resolve_segment_color(cfg, segment, theme, ThemeToken::Dim);
                        pills.push(RenderedPill {
                            segment,
                            text: format_elapsed(dur_ms / 1000),
                            accent,
                            clickable: false,
                            priority: segment.drop_priority(),
                        });
                    }
                }
                StarlineSegment::ExtensionStatuses => {
                    for (_, value) in &extension_statuses {
                        let trimmed = value.trim();
                        if !trimmed.is_empty() {
                            let accent =
                                resolve_segment_color(cfg, segment, theme, ThemeToken::Dim);
                            pills.push(RenderedPill {
                                segment,
                                text: truncate_width(trimmed, 24),
                                accent,
                                clickable: false,
                                priority: segment.drop_priority(),
                            });
                        }
                    }
                }
            }
        }

        pills
    }
}

fn resolve_segment_color(
    cfg: &StarlineConfig,
    segment: StarlineSegment,
    theme: &dyn TuiTheme,
    default_token: ThemeToken,
) -> Color {
    if let Some(spec) = cfg.color_override(segment)
        && let Some(resolved) = theme.resolve_color(spec)
    {
        return resolved;
    }
    theme.fg_color(default_token).unwrap_or(Color::Cyan)
}

fn pill_visual_width(text: &str, use_nerd: bool) -> u16 {
    let text_w = UnicodeWidthStr::width(text);
    let chrome = if use_nerd { 4 } else { 2 };
    u16::try_from(text_w.saturating_add(chrome)).unwrap_or(u16::MAX)
}

fn fit_pills_to_width(
    mut pills: Vec<RenderedPill>,
    width: u16,
    use_nerd: bool,
) -> Vec<RenderedPill> {
    let total_width = |items: &[RenderedPill]| -> u16 {
        let mut total = 0u16;
        for (idx, pill) in items.iter().enumerate() {
            if idx > 0 {
                total = total.saturating_add(1);
            }
            total = total.saturating_add(pill_visual_width(&pill.text, use_nerd));
        }
        total
    };

    while pills.len() > 1 && total_width(&pills) > width {
        if let Some((drop_idx, _)) = pills
            .iter()
            .enumerate()
            .max_by_key(|(idx, p)| (p.priority, *idx))
        {
            pills.remove(drop_idx);
        } else {
            break;
        }
    }
    pills
}

fn truncate_width(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    let budget = max_width.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

impl TuiRegionWidget for StarlineFooterRegion {
    fn id(&self) -> &str {
        "starline.footer"
    }

    fn placement(&self) -> TuiRegionPlacement {
        TuiRegionPlacement::Footer
    }

    fn desired_height(&self, width: u16, _env: &TuiLayoutEnv<'_>, _host: &dyn TuiHost) -> u16 {
        let cfg = self.ui_state.config();
        if !cfg.enabled || width == 0 { 0 } else { 1 }
    }

    fn render(&self, area: Rect, buf: &mut Buffer, env: &TuiLayoutEnv<'_>, host: &dyn TuiHost) {
        if area.is_empty() {
            return;
        }
        let cfg = self.ui_state.config();
        if !cfg.enabled {
            self.ui_state.set_pill_hits(Vec::new());
            return;
        }

        let runtime = self.ui_state.runtime();
        if cfg.git_probe_enabled() {
            runtime.probes().maybe_refresh_git(env.cwd, false);
        }
        if cfg.runtime_probe_enabled() {
            runtime.probes().maybe_refresh_runtime(env.cwd);
        }

        let snap = runtime.snapshot();
        let theme = host.theme();
        let use_nerd = cfg.icon_mode == StarlineIconMode::Nerd && !theme.ascii_only();
        let pill_bg = theme
            .resolve_color("customMessageBg")
            .or_else(|| theme.resolve_color("selectedBg"))
            .unwrap_or(Color::Reset);

        let pills = self.build_pills(&cfg, env, &snap, host, use_nerd);
        let fitted = fit_pills_to_width(pills, area.width.saturating_sub(1), use_nerd);

        let mut col = area.x;
        let right = area.right();
        let y = area.y;
        let mut hits = Vec::with_capacity(fitted.len());

        for (idx, pill) in fitted.iter().enumerate() {
            if idx > 0 {
                if col >= right {
                    break;
                }
                col = col.saturating_add(1);
            }
            let remaining = right.saturating_sub(col);
            if remaining < 3 {
                break;
            }
            let start_x = col;
            let text_style = Style::default()
                .fg(pill.accent)
                .bg(pill_bg)
                .add_modifier(Modifier::BOLD);

            if use_nerd && pill_bg != Color::Reset {
                let cap_style = Style::default().fg(pill_bg);
                let max_text = usize::from(remaining.saturating_sub(4));
                let body = truncate_width(&pill.text, max_text);
                buf.set_string(col, y, "\u{e0b6}", cap_style);
                col = col.saturating_add(1);
                let inner = format!(" {body} ");
                let inner_w = u16::try_from(UnicodeWidthStr::width(inner.as_str())).unwrap_or(0);
                buf.set_string(col, y, &inner, text_style);
                col = col.saturating_add(inner_w);
                if col < right {
                    buf.set_string(col, y, "\u{e0b4}", cap_style);
                    col = col.saturating_add(1);
                }
            } else {
                let max_text = usize::from(remaining.saturating_sub(2));
                let body = truncate_width(&pill.text, max_text);
                let bracket_style = theme.fg(ThemeToken::BorderMuted);
                buf.set_string(col, y, "[", bracket_style);
                col = col.saturating_add(1);
                let body_w = u16::try_from(UnicodeWidthStr::width(body.as_str())).unwrap_or(0);
                buf.set_string(col, y, &body, Style::default().fg(pill.accent));
                col = col.saturating_add(body_w);
                if col < right {
                    buf.set_string(col, y, "]", bracket_style);
                    col = col.saturating_add(1);
                }
            }

            hits.push(PillHitBox {
                segment: pill.segment,
                local_x_start: start_x.saturating_sub(area.x),
                local_x_end: col.saturating_sub(area.x),
                screen_x: start_x,
                screen_y: y,
                clickable: pill.clickable,
            });
        }

        self.ui_state.set_pill_hits(hits);
    }

    fn hover_cursor(
        &self,
        local_x: u16,
        local_y: u16,
        _area: Rect,
        _env: &TuiLayoutEnv<'_>,
        _host: &dyn TuiHost,
    ) -> TuiCursor {
        if local_y != 0 {
            return TuiCursor::Default;
        }
        if self
            .ui_state
            .hit_at(local_x)
            .is_some_and(|hit| hit.clickable)
        {
            TuiCursor::Pointer
        } else {
            TuiCursor::Default
        }
    }

    fn handle_mouse(
        &self,
        mouse: TuiMouseEvent,
        _area: Rect,
        _env: &TuiLayoutEnv<'_>,
        _host: &dyn TuiHost,
    ) -> TuiEffect {
        if mouse.kind != TuiMouseEventKind::Press
            || mouse.button != TuiMouseButton::Left
            || mouse.y != 0
            || mouse.x < 0
        {
            return TuiEffect::None;
        }
        let Ok(local_x) = u16::try_from(mouse.x) else {
            return TuiEffect::None;
        };
        let Some(hit) = self.ui_state.hit_at(local_x) else {
            return TuiEffect::None;
        };
        if !hit.clickable {
            return TuiEffect::None;
        }

        match hit.segment {
            StarlineSegment::Tree | StarlineSegment::Session => {
                TuiEffect::RunCommand("/tree".to_string())
            }
            seg if seg.has_popover() => {
                if self.ui_state.was_just_dismissed(seg) {
                    return TuiEffect::Handled;
                }
                if let Some(launcher) = self.ui_state.launcher().filter(|l| l.is_available())
                    && let Ok(rt) = tokio::runtime::Handle::try_current()
                {
                    let (abort, signal) = AbortHandle::new();
                    let popover = PillPopoverOverlay::new(
                        Arc::clone(&self.ui_state),
                        seg,
                        hit.screen_x,
                        hit.screen_y,
                    )
                    .with_abort(abort);
                    rt.spawn(async move {
                        let _ = launcher.run_overlay(popover, signal).await;
                    });
                    return TuiEffect::Handled;
                }
                match seg {
                    StarlineSegment::Model => TuiEffect::RunCommand("/model".to_string()),
                    StarlineSegment::Thinking => TuiEffect::RunCommand("/thinking".to_string()),
                    other => TuiEffect::RunCommand(format!("/starline {}", other.as_str())),
                }
            }
            _ => TuiEffect::None,
        }
    }

    fn on_tui_event(&self, event: TuiLifecycleEvent<'_>, now_ms: i64) {
        self.ui_state.on_tui_event(&event, now_ms);
    }
}

/// Optional composer top-border hint contributed when `showEditorHint` is enabled.
pub(crate) struct StarlineEditorHint {
    ui_state: Arc<StarlineUiState>,
}

impl StarlineEditorHint {
    pub(crate) fn new(ui_state: Arc<StarlineUiState>) -> Self {
        Self { ui_state }
    }
}

impl TuiEditorHint for StarlineEditorHint {
    fn id(&self) -> &str {
        "starline.editor_hint"
    }

    fn hint(&self, _env: &TuiLayoutEnv<'_>, _host: &dyn TuiHost) -> Option<String> {
        let cfg = self.ui_state.config();
        if !cfg.enabled || !cfg.show_editor_hint {
            return None;
        }
        let snap = self.ui_state.runtime().snapshot();
        let mut parts = Vec::new();
        if let Some(pct) = snap.context_pct() {
            parts.push(format!("ctx {pct:.0}%"));
        }
        if let Some(tps) = snap.last_tps {
            parts.push(format!("{tps:.0} t/s"));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}
