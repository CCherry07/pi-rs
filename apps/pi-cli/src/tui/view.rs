//! Pure Ratatui layout calculation and widget rendering for the interactive TUI.

use std::path::Path;
use std::time::Instant;

use pi_coding::ProjectTrustOption;
use pi_settings::QuietStartupSetting;
use ratatui::layout::{Constraint, Direction, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use super::bottom_pane::{BottomPaneView, draw_bottom_pane_view};
use super::components::SelectionList;
use super::components::scrollbar;
use super::components::selector_chrome::{arrow_select_row, dynamic_border_line, key_hints_line};
use super::layout_cache::{cached_transcript_layout, desired_transcript_height};
use super::pi_logo::{pi_logo_spans, pi_wordmark_spans, supports_pi_logo};
use super::search;
use super::session_catalog::compact_path;
use super::slash_commands::{
    CommandSuggestion, cached_suggestions_for_app, command_query, completion_panel_visible,
    model_query, resume_query,
};
use super::state::App;
use super::terminal::{TerminalAppearance, UiPalette};
use super::text_selection::ScreenTextSurface;
use super::transcript::{ToolState, TranscriptItem, truncate_end};
use super::{footer, presentation, theme, tool_renderers};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(in crate::tui) struct UiAreas {
    pub(in crate::tui) header: Rect,
    pub(in crate::tui) above_editor: Rect,
    pub(in crate::tui) below_editor: Rect,
    pub(in crate::tui) transcript: Rect,
    pub(in crate::tui) context: Rect,
    pub(in crate::tui) composer: Rect,
    pub(in crate::tui) footer: Rect,
    pub(in crate::tui) gutter: u16,
    pub(in crate::tui) ime_cursor: Option<ratatui::layout::Position>,
}

pub(in crate::tui) fn startup_header_height(app: &App, width: u16, _gutter: u16) -> u16 {
    if width == 0 {
        return 0;
    }
    let active_theme = app.active_theme(app.effective_appearance());
    let lines = cached_startup_header_lines(app, usize::from(width), &active_theme);
    if lines.is_empty() {
        return 0;
    }
    u16::try_from(lines.len()).unwrap_or(u16::MAX)
}

pub(in crate::tui) fn composer_embeds_working(app: &App) -> bool {
    app.trust_prompt.is_none()
        && app.active_bottom_view().is_none()
        && app
            .extension_surface
            .height(pi_plugin::UiRegionPlacement::Editor, 100)
            == 0
}

fn has_active_extension_tui_regions(root: Rect, app: &App) -> bool {
    use pi_plugin::ratatui::TuiRegionPlacement as RP;
    let max_region = root.height / 3;
    if max_region == 0 || root.width == 0 {
        return false;
    }
    super::ratatui_host::tui_regions_height(app, RP::Header, root.width, max_region) > 0
        || super::ratatui_host::tui_regions_height(app, RP::AboveEditor, root.width, max_region) > 0
        || super::ratatui_host::tui_regions_height(app, RP::BelowEditor, root.width, max_region) > 0
}

fn has_host_error_status(app: &App) -> bool {
    status_tone(app) == Color::Red && !app.status.trim().is_empty()
}

fn effective_footer_height(root: Rect, app: &App, has_footer_status: bool) -> u16 {
    use pi_plugin::ratatui::TuiRegionPlacement as RP;
    let max_region = root.height / 3;
    let tui_footer =
        super::ratatui_host::tui_regions_height(app, RP::Footer, root.width, max_region);
    if tui_footer > 0 {
        let extra_err = u16::from(has_host_error_status(app));
        tui_footer
            .saturating_add(extra_err)
            .min(max_region.max(tui_footer))
    } else {
        footer::footer_line_count(has_footer_status, root.height)
    }
}

fn draw_effective_footer(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    app: &App,
    palette: UiPalette,
) {
    use pi_plugin::ratatui::TuiRegionPlacement as RP;
    if area.is_empty() {
        return;
    }
    let tui_footer_h =
        super::ratatui_host::tui_regions_height(app, RP::Footer, area.width, area.height);
    if tui_footer_h > 0 {
        let show_err = has_host_error_status(app) && area.height > tui_footer_h;
        let region_area = Rect::new(area.x, area.y, area.width, tui_footer_h);
        super::ratatui_host::draw_tui_regions(app, RP::Footer, region_area, frame.buffer_mut());
        if show_err {
            let active_theme = app.active_theme(palette.terminal_appearance);
            let err_style = active_theme.fg(theme::FgToken::Error);
            let err_row = Rect::new(area.x, area.y.saturating_add(tui_footer_h), area.width, 1);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(app.status.trim(), err_style))),
                err_row,
            );
        }
    } else {
        draw_footer(frame, area, app, palette);
    }
}

pub(in crate::tui) fn ui_areas(root: Rect, app: &App) -> UiAreas {
    if root.is_empty() {
        return UiAreas::default();
    }

    let gutter = horizontal_gutter(root.width);
    if let Some(view) = app.active_bottom_view() {
        let ext_statuses = app.extension_surface.extension_statuses();
        let has_footer_status =
            !ext_statuses.is_empty() || footer::has_transient_status(&app.status, 0);
        let footer_height = effective_footer_height(root, app, has_footer_status);
        let view_budget = root.height.saturating_sub(footer_height).max(3);
        let desired_view_height = view.desired_height(app, view_budget).min(view_budget);
        let areas = if app.fullscreen {
            Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(0),
                    Constraint::Length(desired_view_height),
                    Constraint::Length(footer_height),
                ])
                .split(root)
        } else {
            let transcript_height = desired_transcript_height(app, root.width, gutter).min(
                root.height
                    .saturating_sub(desired_view_height)
                    .saturating_sub(footer_height),
            );
            Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(transcript_height),
                    Constraint::Length(desired_view_height),
                    Constraint::Length(footer_height),
                    Constraint::Min(0),
                ])
                .split(root)
        };
        return UiAreas {
            transcript: areas[0],
            composer: areas[1],
            footer: areas[2],
            gutter,
            ..UiAreas::default()
        };
    }
    if app.extension_surface.has_regions() || has_active_extension_tui_regions(root, app) {
        return extension_areas(root, app);
    }
    let editor_pad = u16::from(app.ui_settings.editor_padding_x);
    let content_width = root
        .width
        .saturating_sub(editor_pad.saturating_mul(2))
        .max(1);
    let max_editor_rows = ((f32::from(root.height) * 0.3).floor() as u16).max(5);
    let total_rows = app.input.visual_max_row(content_width);
    let desired_composer_height = u16::try_from(total_rows.saturating_add(1))
        .unwrap_or(max_editor_rows)
        .clamp(1, max_editor_rows)
        .saturating_add(2);
    let suggestions = cached_suggestions_for_app(app);
    let queue_count = app.queue.steering.len() + app.queue.follow_up.len();
    let has_completion_panel = completion_panel_visible(app);
    let ext_statuses = app.extension_surface.extension_statuses();
    let has_footer_status =
        !ext_statuses.is_empty() || footer::has_transient_status(&app.status, 0);
    // Keep Footer visible even when the autocomplete dropdown is open (matching legacy/pi).
    let footer_height = effective_footer_height(root, app, has_footer_status);
    let available_after_chrome = root.height.saturating_sub(footer_height);
    let composer_height = desired_composer_height
        .min(available_after_chrome.saturating_sub(1))
        .max(available_after_chrome.min(3));
    let max_visible_suggestions =
        usize::from(app.ui_settings.autocomplete_max_visible.clamp(3, 20));
    let context_count = if has_completion_panel {
        // Reserve one trailing blank row beneath completion entries/notices so text does not
        // collide visually with full-height footer pills (e.g. Starline).
        let content_rows = if suggestions.is_empty() {
            1
        } else {
            let overflow_row = usize::from(suggestions.len() > max_visible_suggestions);
            suggestions.len().min(max_visible_suggestions) + overflow_row
        };
        content_rows.saturating_add(1)
    } else if queue_count > 0 {
        // Spacer(1) + queued messages + " ↳ alt+up to edit all queued messages"
        queue_count.saturating_add(2)
    } else {
        0
    };
    let desired_context_height = u16::try_from(context_count).unwrap_or(8);
    let context_budget = root
        .height
        .saturating_sub(footer_height)
        .saturating_sub(composer_height)
        .saturating_sub(1);
    let context_height = desired_context_height.min(context_budget);
    let transcript_budget = root
        .height
        .saturating_sub(footer_height)
        .saturating_sub(composer_height)
        .saturating_sub(context_height);
    let transcript_height = if app.fullscreen {
        transcript_budget
    } else {
        desired_transcript_height(app, root.width, gutter).min(transcript_budget)
    };
    let areas = if has_completion_panel {
        if app.fullscreen {
            Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(0),
                    Constraint::Length(composer_height),
                    Constraint::Length(context_height),
                    Constraint::Length(footer_height),
                ])
                .split(root)
        } else {
            Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(transcript_height),
                    Constraint::Length(composer_height),
                    Constraint::Length(context_height),
                    Constraint::Length(footer_height),
                    Constraint::Min(0),
                ])
                .split(root)
        }
    } else if app.fullscreen {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(0),
                Constraint::Length(context_height),
                Constraint::Length(composer_height),
                Constraint::Length(footer_height),
            ])
            .split(root)
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(transcript_height),
                Constraint::Length(context_height),
                Constraint::Length(composer_height),
                Constraint::Length(footer_height),
                Constraint::Min(0),
            ])
            .split(root)
    };

    if has_completion_panel {
        UiAreas {
            transcript: areas[0],
            composer: areas[1],
            context: areas[2],
            footer: areas[3],
            gutter,
            ..UiAreas::default()
        }
    } else {
        UiAreas {
            transcript: areas[0],
            context: areas[1],
            composer: areas[2],
            footer: areas[3],
            gutter,
            ..UiAreas::default()
        }
    }
}

pub(in crate::tui) fn draw(frame: &mut ratatui::Frame<'_>, app: &App, palette: UiPalette) {
    let _ = draw_with_areas(frame, app, palette);
}

pub(in crate::tui) fn draw_with_areas(
    frame: &mut ratatui::Frame<'_>,
    app: &App,
    palette: UiPalette,
) -> UiAreas {
    draw_with_areas_and_cursor_mode(
        frame,
        app,
        palette,
        super::terminal::hardware_cursor_enabled(),
    )
}

pub(in crate::tui) fn draw_with_areas_and_cursor_mode(
    frame: &mut ratatui::Frame<'_>,
    app: &App,
    palette: UiPalette,
    show_hardware_cursor: bool,
) -> UiAreas {
    let root = frame.area();
    app.last_tui_region_areas.borrow_mut().clear();
    app.last_plugin_popover_area.set(Rect::default());
    app.last_plugin_bottom_pane_area.set(Rect::default());
    app.appearance.set(palette.terminal_appearance);
    app.has_terminal_background.set(palette.has_background());
    app.terminal_colors.set(palette.terminal_colors);
    let effective_appearance = app.effective_appearance();
    let palette =
        palette.with_effective_appearance(effective_appearance, app.theme_override.is_some());
    let active_theme = app.active_theme(effective_appearance);
    app.extension_surface.set_palette(palette);
    app.extension_surface
        .set_theme(std::sync::Arc::clone(&active_theme));
    if root.is_empty() {
        return UiAreas::default();
    }
    let has_tui_regions = has_active_extension_tui_regions(root, app);
    let rendered_areas = if let Some(prompt) = &app.trust_prompt
        && app.active_bottom_view() != Some(BottomPaneView::Trust)
    {
        draw_project_trust_prompt_with_theme(
            frame,
            &prompt.cwd,
            &prompt.options,
            prompt.selected,
            &active_theme,
        );
        UiAreas::default()
    } else if (app.extension_surface.has_regions() || has_tui_regions)
        && app.active_bottom_view().is_none()
    {
        draw_extension_layout(frame, app, palette)
    } else {
        let mut areas = ui_areas(root, app);
        let suggestions = cached_suggestions_for_app(app);

        draw_transcript(frame, areas.transcript, app, areas.gutter, palette);
        if let Some(view) = app.active_bottom_view() {
            draw_bottom_pane_view(frame, areas.composer, app, view, palette);
            draw_effective_footer(frame, areas.footer, app, palette);
        } else {
            areas.ime_cursor = draw_composer_with_cursor(frame, areas.composer, app, palette);
            if !areas.context.is_empty() {
                draw_context_panel(frame, areas.context, app, &suggestions, palette);
            }
            draw_effective_footer(frame, areas.footer, app, palette);
        }
        areas
    };

    if let Some(overlay) = &app.plugin_overlay
        && let pi_plugin::ratatui::TuiOverlayPlacement::Popover {
            anchor_x,
            anchor_y,
            max_width,
            max_height,
            ..
        } = overlay.placement()
    {
        let pop_rect = super::ratatui_host::compute_popover_rect(
            root, anchor_x, anchor_y, max_width, max_height,
        );
        if !pop_rect.is_empty() {
            app.last_plugin_popover_area.set(pop_rect);
            frame.render_widget(ratatui::widgets::Clear, pop_rect);
            let md_app = app.effective_markdown_appearance(effective_appearance);
            let host = super::ratatui_host::CliTuiHost::new(
                app,
                &active_theme,
                effective_appearance,
                md_app,
                None,
            );
            overlay.render(pop_rect, frame.buffer_mut(), &host);
        }
    }

    if show_hardware_cursor
        && !app.has_active_plugin_popover()
        && let Some(pos) = rendered_areas.ime_cursor
        && pos.x >= root.x
        && pos.x < root.right()
        && pos.y >= root.y
        && pos.y < root.bottom()
    {
        let buf = frame.buffer_mut();
        let is_wide = {
            let cell = &mut buf[(pos.x, pos.y)];
            cell.set_style(cell.style().remove_modifier(Modifier::REVERSED));
            let sym = cell.symbol();
            !sym.is_ascii() && UnicodeWidthStr::width(sym) > 1
        };
        if is_wide && pos.x + 1 < root.right() {
            let trailing = &mut buf[(pos.x + 1, pos.y)];
            trailing.set_style(trailing.style().remove_modifier(Modifier::REVERSED));
        }
        frame.set_cursor_position(pos);
    }

    if let Some(selection) = app.screen_selection {
        let surface = ScreenTextSurface::capture(frame.buffer_mut());
        surface.paint(frame.buffer_mut(), selection);
    }

    if let Some(message) = app.active_flash(Instant::now()) {
        draw_flash_toast(frame, root, message);
    }
    guard_styled_wide_glyph_trailing_cells(frame.buffer_mut());
    rendered_areas
}

/// Returns true if any cell in `area` holds a wide (multi-column, e.g. CJK/emoji) glyph.
/// Single-column Unicode box-drawing characters (such as Starline's editor borders) return false.
fn buffer_area_has_wide_glyph(buf: &ratatui::buffer::Buffer, area: Rect) -> bool {
    let clamped = area.intersection(buf.area);
    let buf_width = usize::from(buf.area.width);
    if clamped.is_empty() || buf_width == 0 {
        return false;
    }
    let start_x = usize::from(clamped.x.saturating_sub(buf.area.x));
    let end_x = usize::from(clamped.right().saturating_sub(buf.area.x));
    let start_y = usize::from(clamped.y.saturating_sub(buf.area.y));
    let end_y = usize::from(clamped.bottom().saturating_sub(buf.area.y));
    for row in buf
        .content
        .chunks_exact(buf_width)
        .take(end_y)
        .skip(start_y)
    {
        for cell in &row[start_x..end_x] {
            let sym = cell.symbol();
            if !sym.is_ascii() && UnicodeWidthStr::width(sym) > 1 {
                return true;
            }
        }
    }
    false
}

/// Force-emit non-trailing cells across an active editor region so terminals such as
/// xterm.js / VS Code clear orphaned trailing halves of deleted wide CJK/emoji glyphs
/// even when the replacement cell is narrower or unstyled.
fn force_update_non_trailing_cells(buf: &mut ratatui::buffer::Buffer, area: Rect) {
    let clamped = area.intersection(buf.area);
    for y in clamped.y..clamped.bottom() {
        let mut x = clamped.x;
        while x < clamped.right() {
            let cell = &mut buf[(x, y)];
            let sym = cell.symbol();
            let width = if sym.is_ascii() {
                1u16
            } else {
                u16::try_from(UnicodeWidthStr::width(sym).max(1)).unwrap_or(1)
            };
            if cell.diff_option == ratatui::buffer::CellDiffOption::None {
                cell.set_diff_option(ratatui::buffer::CellDiffOption::AlwaysUpdate);
            }
            x = x.saturating_add(width);
        }
    }
}

/// Work around `ratatui-core`'s `BufferDiff` skipping an unchanged trailing blank cell when a
/// wide character is overwritten by a narrower cell whose *new* style is visible on blanks
/// (`REVERSED`, `UNDERLINED`, `CROSSED_OUT`, blink, or non-reset `bg`).
///
/// In xterm.js (VS Code integrated terminal), overwriting the left half of a 2-column CJK
/// character with a 1-column `REVERSED` block cursor erases the orphaned right half using the
/// active `SGR 7` attribute, leaving permanent white blocks unless the right half is explicitly
/// redrawn with its un-reversed style.
pub(in crate::tui) fn guard_styled_wide_glyph_trailing_cells(buf: &mut ratatui::buffer::Buffer) {
    const VISIBLE_ON_BLANK: Modifier = Modifier::REVERSED
        .union(Modifier::UNDERLINED)
        .union(Modifier::SLOW_BLINK)
        .union(Modifier::RAPID_BLINK)
        .union(Modifier::CROSSED_OUT);

    let width = usize::from(buf.area.width);
    if width < 2 || buf.area.height == 0 {
        return;
    }
    for row in buf.content.chunks_exact_mut(width) {
        let mut x = 0usize;
        while x < width {
            let cell = &row[x];
            let bleeds = cell.diff_option != ratatui::buffer::CellDiffOption::Skip
                && (cell.bg != Color::Reset || cell.modifier.intersects(VISIBLE_ON_BLANK));
            if !bleeds {
                x += 1;
                continue;
            }
            let cell_bg = cell.bg;
            let cell_vis = cell.modifier & VISIBLE_ON_BLANK;
            let sym = cell.symbol();
            let cell_width = if sym.len() == 1 && sym.as_bytes()[0].is_ascii() {
                1usize
            } else {
                UnicodeWidthStr::width(sym).max(1)
            };
            let next_x = x.saturating_add(cell_width);
            if next_x < width {
                let next = &mut row[next_x];
                if next.diff_option == ratatui::buffer::CellDiffOption::None
                    && (next.bg != cell_bg || (next.modifier & VISIBLE_ON_BLANK) != cell_vis)
                {
                    next.set_diff_option(ratatui::buffer::CellDiffOption::AlwaysUpdate);
                }
            }
            x = next_x;
        }
    }
}

fn draw_flash_toast(frame: &mut ratatui::Frame<'_>, root: Rect, message: &str) {
    if root.width < 3 || root.height == 0 {
        return;
    }
    let label = truncate_end(&format!(" {message} "), usize::from(root.width));
    let width = u16::try_from(UnicodeWidthStr::width(label.as_str())).unwrap_or(root.width);
    let x = root.right().saturating_sub(width);
    let toast_area = Rect::new(x, root.y, width, 1);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            label,
            Style::default().add_modifier(Modifier::REVERSED),
        ))),
        toast_area,
    );
}

pub(in crate::tui) fn draw_project_trust_prompt(
    frame: &mut ratatui::Frame<'_>,
    cwd: &Path,
    options: &[ProjectTrustOption],
    selected: usize,
) {
    let theme = theme::Theme::system(TerminalAppearance::Dark);
    draw_project_trust_prompt_with_theme(frame, cwd, options, selected, &theme);
}

fn draw_project_trust_prompt_with_theme(
    frame: &mut ratatui::Frame<'_>,
    cwd: &Path,
    options: &[ProjectTrustOption],
    selected: usize,
    active_theme: &theme::Theme,
) {
    let root = frame.area();
    frame.render_widget(Clear, root);
    let area = inset(root, horizontal_gutter(root.width));
    let width = usize::from(area.width);
    let mut lines = vec![
        dynamic_border_line(area.width, theme::FgToken::Border, active_theme),
        Line::from(vec![
            Span::raw(" "),
            Span::styled(
                "Trust project folder?",
                active_theme
                    .fg(theme::FgToken::Accent)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::raw(" "),
            Span::styled(
                cwd.display().to_string(),
                active_theme.fg(theme::FgToken::Muted),
            ),
        ]),
        Line::default(),
        Line::from(vec![
            Span::raw(" "),
            Span::styled(
                "This allows pi to load .pi settings and resources, install missing project packages, and execute project extensions.",
                active_theme.fg(theme::FgToken::Text),
            ),
        ]),
        Line::default(),
    ];
    for (index, option) in options.iter().enumerate() {
        let is_selected = index == selected.min(options.len().saturating_sub(1));
        lines.push(arrow_select_row(
            is_selected,
            None,
            &option.label,
            "",
            width.saturating_sub(3),
            width,
            active_theme,
        ));
    }
    lines.push(Line::default());
    lines.push(key_hints_line(
        &[
            ("↑↓", "select"),
            ("enter", "confirm"),
            ("esc", "do not trust"),
        ],
        active_theme,
    ));
    lines.push(dynamic_border_line(
        area.width,
        theme::FgToken::Border,
        active_theme,
    ));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

pub(in crate::tui) fn horizontal_gutter(width: u16) -> u16 {
    match width {
        0..=39 => 0,
        40..=79 => 1,
        _ => 2,
    }
}

pub(in crate::tui) fn inset(area: Rect, horizontal: u16) -> Rect {
    area.inner(Margin::new(horizontal.min(area.width / 3), 0))
}

pub(in crate::tui) fn draw_transcript(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    app: &App,
    gutter: u16,
    palette: UiPalette,
) {
    if area.is_empty() {
        app.last_transcript_area.set(Rect::default());
        app.clear_transcript_scroll_bounds();
        app.jump_to_latest_rect.set(None);
        return;
    }
    app.last_transcript_area.set(area);
    app.jump_to_latest_rect.set(None);
    app.has_terminal_background.set(palette.has_background());
    app.terminal_colors.set(palette.terminal_colors);
    let effective_appearance = app
        .theme_override
        .as_ref()
        .map_or(palette.terminal_appearance, |theme| theme.appearance);
    let palette =
        palette.with_effective_appearance(effective_appearance, app.theme_override.is_some());
    let active_theme = app.active_theme(effective_appearance);
    let scrollbar_mode = app.ui_settings.fullscreen_scrollbar;
    let content_width = scrollbar::transcript_content_width(area.width, scrollbar_mode);
    let layout = cached_transcript_layout(app, content_width, gutter, effective_appearance);
    let startup_height = layout.startup_height;
    let line_count = layout.line_count;
    let content_area = Rect::new(area.x, area.y, content_width, area.height);
    let viewport = usize::from(area.height);
    let max_scroll = line_count.saturating_sub(viewport);
    let scroll = app.sync_transcript_scroll(max_scroll);
    let viewport_end = scroll.saturating_add(viewport);

    if startup_height > 0 {
        draw_startup_header(
            frame,
            content_area,
            app,
            gutter,
            palette,
            startup_height,
            scroll,
            viewport_end,
        );
    }

    let first_visible = layout
        .blocks
        .partition_point(|block| block.start.saturating_add(block.height) <= scroll);
    let mut hyperlinks_supported: Option<bool> = None;

    for block in &layout.blocks[first_visible..] {
        if block.start >= viewport_end {
            break;
        }
        let block_end = block.start.saturating_add(block.height);
        let visible_start = block.start.max(scroll);
        let visible_end = block_end.min(viewport_end);
        if visible_start >= visible_end {
            continue;
        }

        let visible_y = visible_start.saturating_sub(scroll);
        let screen_y = area
            .y
            .saturating_add(u16::try_from(visible_y).unwrap_or(u16::MAX));
        let visible_height = u16::try_from(visible_end.saturating_sub(visible_start))
            .unwrap_or(u16::MAX)
            .min(area.bottom().saturating_sub(screen_y));

        let content_scroll = visible_start.saturating_sub(block.start);
        let content_visible_end = content_scroll.saturating_add(usize::from(visible_height));
        for &(background_start, background_end, bg_color) in block.background_spans.iter() {
            let visible_background_start = background_start.max(content_scroll);
            let visible_background_end = background_end.min(content_visible_end);
            if visible_background_start >= visible_background_end {
                continue;
            }
            let background_y = screen_y.saturating_add(
                u16::try_from(visible_background_start.saturating_sub(content_scroll))
                    .unwrap_or(u16::MAX),
            );
            let background_height =
                u16::try_from(visible_background_end.saturating_sub(visible_background_start))
                    .unwrap_or(u16::MAX)
                    .min(content_area.bottom().saturating_sub(background_y));
            frame.render_widget(
                Block::default().style(Style::default().bg(bg_color)),
                Rect::new(
                    content_area.x,
                    background_y,
                    content_area.width,
                    background_height,
                ),
            );
        }
        let target_rect = Rect::new(content_area.x, screen_y, content_area.width, visible_height);
        if block.working {
            let lines = vec![working_status_line_for_app(
                app,
                &active_theme,
                usize::from(app.ui_settings.output_pad),
            )];
            frame.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: false })
                    .scroll((u16::try_from(content_scroll).unwrap_or(u16::MAX), 0)),
                target_rect,
            );
        } else if let Some(row_starts) = block.wrapped_row_starts.as_deref() {
            if !row_starts.is_empty() {
                let lo = row_starts
                    .partition_point(|&start| start <= content_scroll)
                    .saturating_sub(1);
                let hi = row_starts
                    .partition_point(|&start| start < content_visible_end)
                    .min(block.lines.len());
                if lo < hi {
                    let local_scroll = content_scroll.saturating_sub(row_starts[lo]);
                    frame.render_widget(
                        Paragraph::new(block.lines[lo..hi].to_vec())
                            .wrap(Wrap { trim: false })
                            .scroll((u16::try_from(local_scroll).unwrap_or(u16::MAX), 0)),
                        target_rect,
                    );
                }
            }
        } else {
            let start_idx = content_scroll.min(block.lines.len());
            let end_idx = content_visible_end.min(block.lines.len());
            let buf = frame.buffer_mut();
            for (row_offset, line) in block.lines[start_idx..end_idx].iter().enumerate() {
                let row_y = screen_y.saturating_add(u16::try_from(row_offset).unwrap_or(u16::MAX));
                if row_y >= target_rect.bottom() {
                    break;
                }
                ratatui::widgets::Widget::render(
                    line,
                    Rect::new(content_area.x, row_y, content_area.width, 1),
                    buf,
                );
            }
        }
        if let Some((hovered_key, _)) = &app.hovered_tui_spot {
            let hover_bg = active_theme.bg_color(theme::BgToken::SelectedBg);
            let accent_fg = active_theme.fg_color(theme::FgToken::Accent);
            let success_fg = active_theme.fg_color(theme::FgToken::Success);
            for spot in block.tui_spots.iter() {
                if spot.hover_band == pi_plugin::ratatui::TuiHoverBand::None
                    || spot.key() != *hovered_key
                {
                    continue;
                }
                if spot.line < content_scroll || spot.line >= content_visible_end {
                    continue;
                }
                let sy = screen_y.saturating_add(
                    u16::try_from(spot.line.saturating_sub(content_scroll)).unwrap_or(u16::MAX),
                );
                if sy >= content_area.bottom() {
                    continue;
                }
                let (x0, x1) = match spot.hover_band {
                    pi_plugin::ratatui::TuiHoverBand::FullLine => {
                        (content_area.x, content_area.right())
                    }
                    pi_plugin::ratatui::TuiHoverBand::SpanRange => (
                        content_area
                            .x
                            .saturating_add(u16::try_from(spot.col_start).unwrap_or(u16::MAX))
                            .min(content_area.right()),
                        content_area
                            .x
                            .saturating_add(u16::try_from(spot.col_end).unwrap_or(u16::MAX))
                            .min(content_area.right()),
                    ),
                    pi_plugin::ratatui::TuiHoverBand::None => continue,
                };
                let buf = frame.buffer_mut();
                let is_copy_chip = spot.action_id == "copy_chip";
                let mut swapped_arrow = false;
                for x in x0..x1 {
                    if let Some(cell) = buf.cell_mut((x, sy)) {
                        if let Some(bg) = hover_bg {
                            cell.set_bg(bg);
                        }
                        if spot.hover_band == pi_plugin::ratatui::TuiHoverBand::FullLine
                            && !swapped_arrow
                        {
                            match cell.symbol() {
                                "▸" => {
                                    cell.set_symbol("▶");
                                    swapped_arrow = true;
                                }
                                "▾" => {
                                    cell.set_symbol("▼");
                                    swapped_arrow = true;
                                }
                                _ => {}
                            }
                        }
                        if is_copy_chip && Some(cell.fg) != success_fg {
                            if let Some(fg) = accent_fg {
                                cell.set_fg(fg);
                            }
                            cell.set_style(cell.style().add_modifier(Modifier::BOLD));
                        }
                    }
                }
            }
        }
        if let Some(index) = block.extension_index {
            app.extension_surface.record_transcript_graphics(
                index,
                Rect::new(content_area.x, screen_y, content_area.width, visible_height),
                content_scroll,
            );
        } else {
            if !block.links.is_empty()
                && *hyperlinks_supported
                    .get_or_insert_with(super::terminal::supports_osc8_hyperlinks)
            {
                for link in block.links.iter() {
                    if link.line < content_scroll || link.line >= content_visible_end {
                        continue;
                    }
                    let link_y = screen_y.saturating_add(
                        u16::try_from(link.line.saturating_sub(content_scroll)).unwrap_or(u16::MAX),
                    );
                    let col_start = u16::try_from(link.col_start).unwrap_or(u16::MAX);
                    let col_end = u16::try_from(link.col_end).unwrap_or(u16::MAX);
                    if col_start < content_area.width
                        && col_end > col_start
                        && link_y < content_area.bottom()
                    {
                        let width = col_end.min(content_area.width).saturating_sub(col_start);
                        app.extension_surface.record_link(
                            &link.url,
                            Rect::new(content_area.x.saturating_add(col_start), link_y, width, 1),
                        );
                    }
                }
            }
            if app.ui_settings.show_images {
                let pad = u16::from(app.ui_settings.output_pad);
                for img in block.images.iter() {
                    let img_start = img.line;
                    let img_end = img.line.saturating_add(usize::from(img.height.max(1)));
                    if img_start < content_scroll || img_end > content_visible_end {
                        continue;
                    }
                    let Some((mime, b64)) = app.resolve_inline_image(&img.url) else {
                        continue;
                    };
                    let img_y = screen_y.saturating_add(
                        u16::try_from(img_start.saturating_sub(content_scroll)).unwrap_or(u16::MAX),
                    );
                    let img_w = content_area
                        .width
                        .saturating_sub(pad.saturating_mul(2))
                        .clamp(1, 60);
                    let img_h = img.height.min(content_area.bottom().saturating_sub(img_y));
                    if img_h > 0 {
                        app.extension_surface.record_image(
                            &b64,
                            &mime,
                            &img.alt,
                            Rect::new(content_area.x.saturating_add(pad), img_y, img_w, img_h),
                        );
                    }
                }
            }
        }
    }

    if app.search.active {
        search::paint_search_highlights(
            frame.buffer_mut(),
            content_area,
            content_width,
            scroll,
            &app.search,
            &active_theme,
        );
    }

    if let Some(geom) = scrollbar::scrollbar_geometry(
        area,
        line_count,
        scroll,
        scrollbar_mode,
        &app.scrollbar_interaction,
        false,
        Instant::now(),
    ) {
        scrollbar::paint_scrollbar(
            frame.buffer_mut(),
            geom,
            app.scrollbar_interaction.is_active(),
            active_theme.fg(theme::FgToken::ScrollbarTrack),
            active_theme.fg(theme::FgToken::ScrollbarThumb),
            scrollbar_mode != pi_settings::FullscreenScrollbarSetting::Always,
        );
    }

    if scroll < max_scroll && content_area.width >= 10 && content_area.height > 0 {
        let label = " ↓ Jump to latest message · Ctrl+End ";
        let pill_text = truncate_end(label, usize::from(content_area.width));
        let pill_width =
            u16::try_from(UnicodeWidthStr::width(pill_text.as_str())).unwrap_or(content_area.width);
        let pill_x = content_area
            .x
            .saturating_add(content_area.width.saturating_sub(pill_width) / 2);
        let pill_y = content_area.bottom().saturating_sub(1);
        let pill_rect = Rect::new(pill_x, pill_y, pill_width, 1);
        let mut pill_style = active_theme.fg(theme::FgToken::Text);
        if let Some(bg) = active_theme.bg_color(theme::BgToken::SelectedBg) {
            pill_style = pill_style.bg(bg);
        } else {
            pill_style = pill_style.add_modifier(Modifier::REVERSED);
        }
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(pill_text, pill_style))),
            pill_rect,
        );
        app.jump_to_latest_rect.set(Some(pill_rect));
    }

    if app.search.active {
        search::draw_search_overlay(frame, content_area, &app.search, &active_theme);
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::tui) fn draw_startup_header(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    app: &App,
    _gutter: u16,
    palette: UiPalette,
    height: usize,
    scroll: usize,
    viewport_end: usize,
) {
    let visible_start = scroll.min(height);
    let visible_end = viewport_end.min(height);
    if visible_start >= visible_end {
        return;
    }

    let effective_appearance = app
        .theme_override
        .as_ref()
        .map_or(palette.terminal_appearance, |theme| theme.appearance);
    let active_theme = app.active_theme(effective_appearance);
    let lines = cached_startup_header_lines(app, usize::from(area.width), &active_theme);
    let end = visible_end.min(lines.len());
    if visible_start >= end {
        return;
    }
    let visible_slice = &lines[visible_start..end];
    let visible_height = u16::try_from(visible_slice.len())
        .unwrap_or(u16::MAX)
        .min(area.height);
    let buf = frame.buffer_mut();
    for (row_offset, line) in visible_slice
        .iter()
        .take(usize::from(visible_height))
        .enumerate()
    {
        let y = area.y.saturating_add(row_offset as u16);
        ratatui::widgets::Widget::render(line, Rect::new(area.x, y, area.width, 1), buf);
    }
}

fn cached_startup_header_lines(
    app: &App,
    width: usize,
    theme: &theme::Theme,
) -> std::sync::Arc<Vec<Line<'static>>> {
    let key = super::state::StartupHeaderCacheKey {
        width: width.max(1),
        quiet_startup: app.ui_settings.quiet_startup,
        tools_expanded: app.tools_expanded,
        quantize_256: app.quantize_256,
        expand_key: app.expand_key_hint(),
        styles: [
            theme.fg(theme::FgToken::Dim),
            theme.fg(theme::FgToken::Muted),
            theme.fg(theme::FgToken::MdHeading),
            theme.fg(theme::FgToken::Accent),
            theme.fg(theme::FgToken::MdLink),
            theme.fg(theme::FgToken::Warning),
            theme.fg(theme::FgToken::Success),
        ],
        registered_plugins: app.registered_plugins.clone(),
    };
    if let Some((cached_key, cached_lines)) = app.startup_header_cache.borrow().entry.as_ref()
        && *cached_key == key
    {
        return std::sync::Arc::clone(cached_lines);
    }
    let lines = std::sync::Arc::new(startup_header_lines(app, width, theme));
    app.startup_header_cache.borrow_mut().entry = Some((key, std::sync::Arc::clone(&lines)));
    lines
}

fn key_hint_spans(key: &str, desc: &str, theme: &theme::Theme) -> Vec<Span<'static>> {
    vec![
        Span::styled(key.to_string(), theme.fg(theme::FgToken::Dim)),
        Span::styled(format!(" {desc}"), theme.fg(theme::FgToken::Muted)),
    ]
}

fn startup_header_lines(app: &App, width: usize, theme: &theme::Theme) -> Vec<Line<'static>> {
    let quiet = app.ui_settings.quiet_startup;
    let show_header = quiet == QuietStartupSetting::Off;
    let show_resources = quiet != QuietStartupSetting::All;
    let expanded = app.tools_expanded;
    let width = width.max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();

    if show_header {
        lines.push(Line::default());
        let version = format!("v{}", env!("CARGO_PKG_VERSION"));
        let show_logo = supports_pi_logo();
        let expand_key = app.expand_key_hint();
        let dim = theme.fg(theme::FgToken::Dim);
        let muted = theme.fg(theme::FgToken::Muted);

        let mut header_lines: Vec<Line<'static>> = Vec::new();
        if expanded {
            let expanded_hints: [(&str, &str); 17] = [
                ("escape", "to interrupt"),
                ("ctrl+c", "to clear"),
                ("ctrl+c twice", "to exit"),
                ("ctrl+d", "to exit (empty)"),
                ("ctrl+z", "to suspend"),
                ("ctrl+k", "to delete to end"),
                ("shift+tab", "to cycle thinking level"),
                ("ctrl+p/shift+ctrl+p", "to cycle models"),
                ("ctrl+l", "to select model"),
                (&expand_key, "to expand tools"),
                ("ctrl+t", "to expand thinking"),
                ("ctrl+g", "for external editor"),
                ("/", "for commands"),
                ("!", "to run bash"),
                ("!!", "to run bash (no context)"),
                ("alt+enter", "to queue follow-up"),
                ("alt+up", "to edit all queued messages"),
            ];
            if show_logo {
                let [top_logo, bottom_logo] = pi_logo_spans(app.quantize_256);
                let mut first = top_logo;
                first.push(Span::raw(" "));
                first.push(Span::styled(version, dim));
                header_lines.push(Line::from(first));

                let mut second = bottom_logo;
                second.push(Span::raw(" "));
                second.extend(key_hint_spans(
                    expanded_hints[0].0,
                    expanded_hints[0].1,
                    theme,
                ));
                header_lines.push(Line::from(second));
                for (key, desc) in &expanded_hints[1..] {
                    header_lines.push(Line::from(key_hint_spans(key, desc, theme)));
                }
            } else {
                let mut first = pi_wordmark_spans(app.quantize_256);
                first.push(Span::raw(" "));
                first.push(Span::styled(version, dim));
                header_lines.push(Line::from(first));
                for (key, desc) in &expanded_hints {
                    header_lines.push(Line::from(key_hint_spans(key, desc, theme)));
                }
            }
        } else {
            let mut compact_hints = Vec::new();
            let pairs = [
                ("escape", "interrupt"),
                ("ctrl+c/ctrl+d", "clear/exit"),
                ("/", "commands"),
                ("!", "bash"),
                (expand_key.as_str(), "more"),
            ];
            for (idx, (key, desc)) in pairs.iter().enumerate() {
                if idx > 0 {
                    compact_hints.push(Span::styled(" · ", muted));
                }
                compact_hints.extend(key_hint_spans(key, desc, theme));
            }
            if show_logo {
                let [top_logo, bottom_logo] = pi_logo_spans(app.quantize_256);
                let mut first = top_logo;
                first.push(Span::raw(" "));
                first.push(Span::styled(version, dim));
                header_lines.push(Line::from(first));

                let mut second = bottom_logo;
                second.push(Span::raw(" "));
                second.extend(compact_hints);
                header_lines.push(Line::from(second));
            } else {
                let mut first = pi_wordmark_spans(app.quantize_256);
                first.push(Span::raw(" "));
                first.push(Span::styled(version, dim));
                header_lines.push(Line::from(first));
                header_lines.push(Line::from(compact_hints));
            }
            let suffix = if show_resources {
                " and loaded resources"
            } else {
                ""
            };
            header_lines.push(Line::from(Span::styled(
                format!("Press {expand_key} to show full startup help{suffix}."),
                dim,
            )));
        }
        header_lines.push(Line::default());
        header_lines.push(Line::from(Span::styled(
            "Pi can explain its own features and look up its docs. Ask it how to use or extend Pi.",
            dim,
        )));

        lines.extend(crate::markdown::render::wrap_lines_with_padding(
            header_lines,
            width,
            1,
        ));
        lines.push(Line::default());
    }

    if show_resources && app.registered_plugins.has_resources() {
        let heading_style = theme.fg(theme::FgToken::MdHeading);
        let dim = theme.fg(theme::FgToken::Dim);
        let accent = theme.fg(theme::FgToken::Accent);
        let link = theme.fg(theme::FgToken::MdLink);

        let mut push_section = |title: &str, section_lines: Vec<Line<'static>>| {
            let mut block = Vec::with_capacity(section_lines.len() + 1);
            block.push(Line::from(Span::styled(
                format!("[{title}]"),
                heading_style,
            )));
            block.extend(section_lines);
            lines.extend(crate::markdown::render::wrap_lines_with_padding(
                block, width, 0,
            ));
            lines.push(Line::default());
        };

        if !app.registered_plugins.context_files.is_empty() {
            let body = if expanded {
                app.registered_plugins
                    .context_files
                    .iter()
                    .map(|entry| {
                        Line::from(Span::styled(
                            format!("  {}", compact_path(&entry.path)),
                            dim,
                        ))
                    })
                    .collect()
            } else {
                let compact = app
                    .registered_plugins
                    .context_files
                    .iter()
                    .map(|entry| entry.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                vec![Line::from(Span::styled(format!("  {compact}"), dim))]
            };
            push_section("Context", body);
        }

        if !app.registered_plugins.skills.is_empty() {
            let body = if expanded {
                format_scoped_resource_lines(
                    &app.registered_plugins.skills,
                    accent,
                    link,
                    dim,
                    true,
                )
            } else {
                let mut names: Vec<&str> = app
                    .registered_plugins
                    .skills
                    .iter()
                    .map(|entry| entry.name.as_str())
                    .collect();
                names.sort_unstable();
                vec![Line::from(Span::styled(
                    format!("  {}", names.join(", ")),
                    dim,
                ))]
            };
            push_section("Skills", body);
        }

        if !app.registered_plugins.prompts.is_empty() {
            let body = if expanded {
                format_scoped_resource_lines(
                    &app.registered_plugins.prompts,
                    accent,
                    link,
                    dim,
                    false,
                )
            } else {
                let mut names: Vec<&str> = app
                    .registered_plugins
                    .prompts
                    .iter()
                    .map(|entry| entry.name.as_str())
                    .collect();
                names.sort_unstable();
                vec![Line::from(Span::styled(
                    format!("  {}", names.join(", ")),
                    dim,
                ))]
            };
            push_section("Prompts", body);
        }

        if !app.registered_plugins.js_extensions.is_empty() {
            let body = if expanded {
                app.registered_plugins
                    .js_extensions
                    .iter()
                    .map(|item| Line::from(Span::styled(format!("  {item}"), dim)))
                    .collect()
            } else {
                vec![Line::from(Span::styled(
                    format!("  {}", app.registered_plugins.js_extensions.join(", ")),
                    dim,
                ))]
            };
            push_section("Extensions", body);
        }

        if !app.registered_plugins.rust_plugins.is_empty() {
            let body = if expanded {
                app.registered_plugins
                    .rust_plugins
                    .iter()
                    .map(|item| Line::from(Span::styled(format!("  {item}"), dim)))
                    .collect()
            } else {
                vec![Line::from(Span::styled(
                    format!("  {}", app.registered_plugins.rust_plugins.join(", ")),
                    dim,
                ))]
            };
            push_section("Rust plugins", body);
        }
    }

    if !app.registered_plugins.diagnostics.is_empty() {
        let warning = theme.fg(theme::FgToken::Warning);
        let success = theme.fg(theme::FgToken::Success);
        let dim = theme.fg(theme::FgToken::Dim);
        let mut by_category: std::collections::BTreeMap<
            &str,
            Vec<&pi_session::StartupResourceDiagnostic>,
        > = std::collections::BTreeMap::new();
        for diag in &app.registered_plugins.diagnostics {
            by_category
                .entry(diag.category.as_str())
                .or_default()
                .push(diag);
        }
        for (category, items) in by_category {
            let mut block = Vec::new();
            block.push(Line::from(Span::styled(format!("[{category}]"), warning)));
            for diag in items {
                if let (Some(winner), Some(loser)) = (&diag.winner, &diag.loser) {
                    block.push(Line::from(Span::styled(
                        format!("  {}", diag.message),
                        warning,
                    )));
                    block.push(Line::from(vec![
                        Span::raw("    "),
                        Span::styled("✓ ", success),
                        Span::styled(compact_path(winner), dim),
                    ]));
                    let loser_label = if category == "Skill warnings" {
                        format!("{} (skipped)", compact_path(loser))
                    } else {
                        compact_path(loser)
                    };
                    block.push(Line::from(vec![
                        Span::raw("    "),
                        Span::styled("✗ ", warning),
                        Span::styled(loser_label, dim),
                    ]));
                } else {
                    let suffix = diag
                        .loser
                        .as_deref()
                        .map(|path| format!(" ({})", compact_path(path)))
                        .unwrap_or_default();
                    block.push(Line::from(Span::styled(
                        format!("  {}{suffix}", diag.message),
                        warning,
                    )));
                }
            }
            lines.extend(crate::markdown::render::wrap_lines_with_padding(
                block, width, 0,
            ));
            lines.push(Line::default());
        }
    }

    lines
}

fn format_scoped_resource_lines(
    entries: &[pi_session::StartupResourceEntry],
    accent: Style,
    link: Style,
    dim: Style,
    show_path: bool,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for scope in ["project", "user", "path", "package"] {
        let matching: Vec<&pi_session::StartupResourceEntry> = entries
            .iter()
            .filter(|entry| entry.scope == scope)
            .collect();
        if matching.is_empty() {
            continue;
        }
        lines.push(Line::from(Span::styled(format!("  {scope}"), accent)));
        for entry in matching {
            if let Some(source) = &entry.source {
                lines.push(Line::from(Span::styled(format!("    {source}"), link)));
            }
            let text = if show_path {
                compact_path(&entry.path)
            } else {
                entry.name.clone()
            };
            lines.push(Line::from(Span::styled(format!("    {text}"), dim)));
        }
    }
    lines
}

/// Serializes the rendered transcript with ANSI SGR escape sequences for
/// `fullscreenExitOutput: "transcript"` scrollback reprint on exit.
pub(in crate::tui) fn serialize_transcript_for_exit(
    app: &App,
    width: u16,
    palette: UiPalette,
) -> String {
    let effective_appearance = app
        .theme_override
        .as_ref()
        .map_or(palette.terminal_appearance, |theme| theme.appearance);
    let active_theme = app.active_theme(effective_appearance);
    let width = width.max(1);
    let gutter = horizontal_gutter(width);
    let layout = cached_transcript_layout(app, width, gutter, effective_appearance);
    let mut out = String::new();
    if layout.startup_height > 0 {
        for line in startup_header_lines(app, usize::from(width), &active_theme) {
            append_ansi_line(&mut out, &line, None);
            out.push('\n');
        }
    }
    let mut prev_end = layout.startup_height;
    for block in &layout.blocks {
        while prev_end < block.start {
            out.push('\n');
            prev_end += 1;
        }
        let default_bg = block.background_spans.first().map(|&(_, _, bg)| bg);
        for line in block.lines.iter() {
            append_ansi_line(&mut out, line, line.style.bg.or(default_bg));
            out.push('\n');
        }
        prev_end = block.start.saturating_add(block.height);
    }
    out
}

fn append_ansi_line(out: &mut String, line: &Line<'_>, fallback_bg: Option<Color>) {
    for span in &line.spans {
        let mut style = line.style.patch(span.style);
        if style.bg.is_none() {
            style.bg = fallback_bg;
        }
        let sgr = style_to_sgr(style);
        if !sgr.is_empty() {
            out.push_str(&sgr);
            out.push_str(&span.content);
            out.push_str("\x1b[0m");
        } else {
            out.push_str(&span.content);
        }
    }
}

fn style_to_sgr(style: Style) -> String {
    use std::fmt::Write as _;
    let mut codes = String::new();
    let mut push_code = |part: &str| {
        if !codes.is_empty() {
            codes.push(';');
        }
        codes.push_str(part);
    };
    if style.add_modifier.contains(Modifier::BOLD) {
        push_code("1");
    }
    if style.add_modifier.contains(Modifier::DIM) {
        push_code("2");
    }
    if style.add_modifier.contains(Modifier::ITALIC) {
        push_code("3");
    }
    if style.add_modifier.contains(Modifier::UNDERLINED) {
        push_code("4");
    }
    if style.add_modifier.contains(Modifier::REVERSED) {
        push_code("7");
    }
    if style.add_modifier.contains(Modifier::CROSSED_OUT) {
        push_code("9");
    }
    if let Some(fg) = style.fg {
        append_ansi_color(&mut codes, fg, false);
    }
    if let Some(bg) = style.bg {
        append_ansi_color(&mut codes, bg, true);
    }
    if codes.is_empty() {
        String::new()
    } else {
        let mut sgr = String::with_capacity(codes.len() + 3);
        let _ = write!(sgr, "\x1b[{codes}m");
        sgr
    }
}

fn append_ansi_color(codes: &mut String, color: Color, background: bool) {
    use std::fmt::Write as _;
    let sep = if codes.is_empty() { "" } else { ";" };
    let base = if background { 48 } else { 38 };
    match color {
        Color::Reset => {}
        Color::Rgb(r, g, b) => {
            let _ = write!(codes, "{sep}{base};2;{r};{g};{b}");
        }
        Color::Indexed(idx) => {
            let _ = write!(codes, "{sep}{base};5;{idx}");
        }
        Color::Black => {
            let _ = write!(codes, "{sep}{}", if background { 40 } else { 30 });
        }
        Color::Red => {
            let _ = write!(codes, "{sep}{}", if background { 41 } else { 31 });
        }
        Color::Green => {
            let _ = write!(codes, "{sep}{}", if background { 42 } else { 32 });
        }
        Color::Yellow => {
            let _ = write!(codes, "{sep}{}", if background { 43 } else { 33 });
        }
        Color::Blue => {
            let _ = write!(codes, "{sep}{}", if background { 44 } else { 34 });
        }
        Color::Magenta => {
            let _ = write!(codes, "{sep}{}", if background { 45 } else { 35 });
        }
        Color::Cyan => {
            let _ = write!(codes, "{sep}{}", if background { 46 } else { 36 });
        }
        Color::Gray => {
            let _ = write!(codes, "{sep}{}", if background { 47 } else { 37 });
        }
        Color::DarkGray => {
            let _ = write!(codes, "{sep}{}", if background { 100 } else { 90 });
        }
        Color::LightRed => {
            let _ = write!(codes, "{sep}{}", if background { 101 } else { 91 });
        }
        Color::LightGreen => {
            let _ = write!(codes, "{sep}{}", if background { 102 } else { 92 });
        }
        Color::LightYellow => {
            let _ = write!(codes, "{sep}{}", if background { 103 } else { 93 });
        }
        Color::LightBlue => {
            let _ = write!(codes, "{sep}{}", if background { 104 } else { 94 });
        }
        Color::LightMagenta => {
            let _ = write!(codes, "{sep}{}", if background { 105 } else { 95 });
        }
        Color::LightCyan => {
            let _ = write!(codes, "{sep}{}", if background { 106 } else { 96 });
        }
        Color::White => {
            let _ = write!(codes, "{sep}{}", if background { 107 } else { 97 });
        }
    }
}

pub(in crate::tui) fn draw_context_panel(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    app: &App,
    suggestions: &[CommandSuggestion],
    palette: UiPalette,
) {
    let active_theme = app.active_theme(palette.terminal_appearance);
    let dim = active_theme.fg(theme::FgToken::Dim);
    let muted = active_theme.fg(theme::FgToken::Muted);
    let input_text = app.input.text_arc();
    let command_query = command_query(&input_text).is_some();
    let model_query = model_query(&input_text).is_some();
    let resume_query = resume_query(&input_text).is_some();
    let at_file = super::slash_commands::at_file_query(&input_text).is_some();
    let lines = if suggestions.is_empty() && model_query {
        vec![Line::from(Span::styled(
            if app.model_specs.is_empty() {
                "  No registered models"
            } else {
                "  No matching models"
            },
            muted,
        ))]
    } else if suggestions.is_empty() && resume_query {
        vec![Line::from(Span::styled(
            if app.session_choices.is_empty() {
                "  No resumable sessions"
            } else {
                "  No matching sessions"
            },
            muted,
        ))]
    } else if suggestions.is_empty() && at_file {
        vec![Line::from(Span::styled("  No matching files", muted))]
    } else if suggestions.is_empty() && command_query {
        vec![Line::from(Span::styled("  No matching commands", muted))]
    } else if suggestions.is_empty() {
        let mut queue_lines = Vec::new();
        if !app.queue.steering.is_empty() || !app.queue.follow_up.is_empty() {
            queue_lines.push(Line::default());
            for text in &app.queue.steering {
                queue_lines.push(Line::from(Span::styled(format!(" Steering: {text}"), dim)));
            }
            for text in &app.queue.follow_up {
                queue_lines.push(Line::from(Span::styled(format!(" Follow-up: {text}"), dim)));
            }
            queue_lines.push(Line::from(Span::styled(
                " ↳ alt+up to edit all queued messages",
                dim,
            )));
        }
        queue_lines
    } else {
        let max_visible = usize::from(app.ui_settings.autocomplete_max_visible.clamp(3, 20));
        draw_command_palette(
            frame,
            area,
            &mut app.command_palette.borrow_mut(),
            suggestions,
            max_visible,
            &active_theme,
        );
        return;
    };
    frame.render_widget(Paragraph::new(lines), area);
}

pub(in crate::tui) fn draw_command_palette(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    selection: &mut SelectionList,
    suggestions: &[CommandSuggestion],
    max_visible: usize,
    theme: &theme::Theme,
) {
    if area.is_empty() || suggestions.is_empty() {
        return;
    }
    let area_width = usize::from(area.width);
    selection.reconcile_len(suggestions.len());
    let selected_index = selection.selected().unwrap_or_default();

    let total = suggestions.len();
    // Leave the final row blank when height >= 2 as visual breathing room above the footer.
    let palette_height = if area.height >= 2 {
        area.height - 1
    } else {
        area.height
    };
    let has_overflow = total > max_visible || total > usize::from(palette_height);
    let visible_rows = if has_overflow && palette_height >= 2 {
        usize::from(palette_height.saturating_sub(1))
            .min(max_visible)
            .max(1)
    } else {
        usize::from(palette_height).min(total)
    };
    let start_index = if total <= visible_rows {
        0
    } else {
        selected_index
            .saturating_sub(visible_rows / 2)
            .min(total.saturating_sub(visible_rows))
    };
    let end_index = (start_index + visible_rows).min(total);

    let max_label_w = suggestions
        .iter()
        .map(|suggestion| {
            let label = suggestion
                .label
                .as_deref()
                .unwrap_or(&suggestion.invocation);
            let hint = suggestion
                .argument_hint
                .as_deref()
                .map_or(0, |h| 1 + UnicodeWidthStr::width(h));
            UnicodeWidthStr::width(label) + hint
        })
        .max()
        .unwrap_or(12);
    let label_width = max_label_w
        .clamp(12, 32)
        .min(area_width.saturating_sub(4).max(1));
    let description_width = area_width.saturating_sub(label_width.saturating_add(4));
    let accent_style = theme.fg(theme::FgToken::Accent);
    let muted_style = theme.fg(theme::FgToken::Muted);
    let text_style = theme.fg(theme::FgToken::Text);

    let mut lines = Vec::with_capacity(visible_rows + usize::from(has_overflow));
    for (index, suggestion) in suggestions
        .iter()
        .enumerate()
        .take(end_index)
        .skip(start_index)
    {
        let selected = index == selected_index;
        let hint = suggestion
            .argument_hint
            .as_deref()
            .map_or_else(String::new, |hint| format!(" {hint}"));
        let raw_label = suggestion
            .label
            .as_deref()
            .unwrap_or(&suggestion.invocation);
        let combined_label = format!("{raw_label}{hint}");
        let label = if suggestion.invocation.starts_with("/skill:") {
            truncate_end(&combined_label, area_width.saturating_sub(3))
        } else {
            truncate_end(&combined_label, label_width)
        };
        let label_padding = label_width.saturating_sub(UnicodeWidthStr::width(label.as_str()));
        let prefix = if selected { "→ " } else { "  " };
        let desc = truncate_end(&suggestion.description, description_width);
        if selected {
            let mut spans = vec![
                Span::styled(prefix, accent_style),
                Span::styled(
                    format!("{label}{}", " ".repeat(label_padding)),
                    accent_style,
                ),
            ];
            if !desc.is_empty() {
                spans.push(Span::styled(format!("  {desc}"), accent_style));
            }
            lines.push(Line::from(spans));
        } else {
            let mut spans = vec![
                Span::raw(prefix),
                Span::styled(format!("{label}{}", " ".repeat(label_padding)), text_style),
            ];
            if !desc.is_empty() {
                spans.push(Span::styled(format!("  {desc}"), muted_style));
            }
            lines.push(Line::from(spans));
        }
    }
    if has_overflow && lines.len() < usize::from(palette_height) {
        lines.push(Line::from(Span::styled(
            format!("  ({}/{})", selected_index + 1, total),
            muted_style,
        )));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

#[cfg(test)]
pub(in crate::tui) fn draw_composer(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    app: &App,
    palette: UiPalette,
) {
    let _ = draw_composer_with_cursor(frame, area, app, palette);
}

fn draw_composer_with_cursor(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    app: &App,
    palette: UiPalette,
) -> Option<ratatui::layout::Position> {
    if area.is_empty() {
        return None;
    }
    app.has_terminal_background.set(palette.has_background());
    app.terminal_colors.set(palette.terminal_colors);
    let active_theme = app.active_theme(palette.terminal_appearance);
    let is_bash_mode = app.input.first_non_whitespace_char() == Some('!');

    let supports_reasoning = app
        .model_specs
        .iter()
        .find(|s| s.provider.as_str() == app.provider && s.id.as_str() == app.model)
        .is_none_or(|s| s.reasoning);
    let border_style = if is_bash_mode {
        active_theme.fg(theme::FgToken::BashMode)
    } else if supports_reasoning {
        active_theme.thinking_border(&app.thinking)
    } else {
        active_theme.thinking_border("off")
    };

    let editor_pad = u16::from(app.ui_settings.editor_padding_x);
    let content_y = area.y.saturating_add(u16::from(area.height > 1));
    let content_h = area
        .height
        .saturating_sub(u16::from(area.height >= 2) + u16::from(area.height >= 3))
        .max(1);
    let inner = Rect::new(
        area.x.saturating_add(editor_pad),
        content_y,
        area.width
            .saturating_sub(editor_pad.saturating_mul(2))
            .max(1),
        content_h,
    );
    let total_rows = app.input.visual_max_row(inner.width);
    let total_lines = total_rows.saturating_add(1);
    let visible_lines = usize::from(inner.height);
    let cursor_row = app.input.cursor_row();
    let hidden_above = cursor_row.saturating_sub(visible_lines.saturating_sub(1));
    let hidden_below = total_lines.saturating_sub(hidden_above.saturating_add(visible_lines));

    // Render top horizontal border (with embedded working/compaction spinner or `↑ N more`)
    if area.height >= 2 {
        let top_line =
            build_editor_top_border(area.width, app, &active_theme, border_style, hidden_above);
        frame.render_widget(
            Paragraph::new(top_line),
            Rect::new(area.x, area.y, area.width, 1),
        );
    }
    // Render bottom horizontal border (with `↓ N more` when text overflows below)
    if area.height >= 3 {
        let bottom_line = build_editor_bottom_border(area.width, border_style, hidden_below);
        frame.render_widget(
            Paragraph::new(bottom_line),
            Rect::new(area.x, area.bottom() - 1, area.width, 1),
        );
    }

    frame.render_widget(app.input.widget(), inner);
    let cursor = app
        .input
        .rendered_cursor_position(inner, frame.buffer_mut());

    // Force-emit non-trailing composer cells only while wide CJK/emoji characters are present
    // (or on the immediate cleanup frame after deleting the last one) so pure-ASCII typing and
    // idle frames retain full Ratatui buffer diffing.
    let has_wide = app.input.has_non_ascii();
    let prev_had_wide = app.composer_had_wide_glyphs.replace(has_wide);
    if has_wide || prev_had_wide {
        force_update_non_trailing_cells(frame.buffer_mut(), inner);
    }
    cursor
}

fn build_editor_top_border(
    width: u16,
    app: &App,
    theme: &theme::Theme,
    border_style: Style,
    hidden_above: usize,
) -> Line<'static> {
    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let w = usize::from(width);
    if w == 0 {
        return Line::default();
    }
    let active_status: Option<(Vec<String>, Style, Style)> = if app.compacting {
        Some((
            vec!["Compacting context... (esc to cancel)".to_string()],
            border_style,
            border_style,
        ))
    } else if app.bash_line.is_some() {
        Some((
            vec!["Shell running... (esc to cancel)".to_string()],
            theme.fg(theme::FgToken::BashMode),
            theme.fg(theme::FgToken::Muted),
        ))
    } else if (app.is_running
        || app.awaiting_assistant
        || app.working_started_at.is_some()
        || app.status == "Working...")
        && !app.extension_surface.hide_working()
    {
        // Match legacy/pi WorkingStatusIndicator embedded in editor border:
        // spinner & "Working" both use the editor border color.
        let candidates = if let Some(summary) = app.activities.active_border_summary(2) {
            let word = summary.kind_word();
            vec![
                format!("Working · {} {word} ({})", summary.count, summary.detail),
                format!("Working · {} {word}", summary.count),
                "Working".to_string(),
            ]
        } else {
            vec!["Working".to_string()]
        };
        Some((candidates, border_style, border_style))
    } else if !app.extension_surface.hide_working()
        && let Some(summary) = app.activities.active_border_summary(2)
    {
        let candidates = if summary.count == 1 {
            vec![
                format!("{} · {}", summary.capitalized_singular(), summary.detail),
                format!("1 {}", summary.singular_kind),
            ]
        } else {
            vec![
                format!(
                    "{} {} · {}",
                    summary.count, summary.plural_kind, summary.detail
                ),
                format!("{} {}", summary.count, summary.plural_kind),
            ]
        };
        Some((
            candidates,
            theme.fg(theme::FgToken::Accent),
            theme.fg(theme::FgToken::Muted),
        ))
    } else {
        None
    };

    let mut right_parts = Vec::new();
    if let Some(paste_hint) = app.input.paste_expand_hint() {
        right_parts.push(paste_hint.to_string());
    }
    right_parts.extend(super::ratatui_host::collect_tui_editor_hints(app, width));
    let right_hint: Option<String> = (!right_parts.is_empty()).then(|| right_parts.join(" · "));
    let right_style = theme.fg(theme::FgToken::Muted);

    if let Some((candidates, spinner_style, text_style)) = active_status {
        let spinner = SPINNER[app.animation_frame % SPINNER.len()];
        let spinner_w = UnicodeWidthStr::width(spinner);
        if let Some(label) = candidates
            .iter()
            .find(|candidate| w >= spinner_w + 1 + UnicodeWidthStr::width(candidate.as_str()) + 5)
        {
            let badge_w = spinner_w + 1 + UnicodeWidthStr::width(label.as_str());
            let left_w = badge_w + 4;
            if let Some(hint) = right_hint.as_deref() {
                let hint_w = UnicodeWidthStr::width(hint);
                let right_w = hint_w + 4;
                if w >= left_w + 1 + right_w {
                    let mid = w - left_w - right_w;
                    return Line::from(vec![
                        Span::styled("── ", border_style),
                        Span::styled(format!("{spinner} "), spinner_style),
                        Span::styled(label.clone(), text_style),
                        Span::styled(format!(" {} ", "─".repeat(mid)), border_style),
                        Span::styled(hint.to_string(), right_style),
                        Span::styled(" ──", border_style),
                    ]);
                }
            }
            let trailing = w - left_w;
            return Line::from(vec![
                Span::styled("── ", border_style),
                Span::styled(format!("{spinner} "), spinner_style),
                Span::styled(label.clone(), text_style),
                Span::styled(format!(" {}", "─".repeat(trailing)), border_style),
            ]);
        }
        // Narrow fallback: centered spinner-only (`───⠋───`, matching `renderSpinnerInBorder`).
        if w >= spinner_w + 2 {
            let left = (w - spinner_w) / 2;
            let right = w - spinner_w - left;
            return Line::from(vec![
                Span::styled("─".repeat(left), border_style),
                Span::styled(spinner.to_string(), spinner_style),
                Span::styled("─".repeat(right), border_style),
            ]);
        }
        return Line::from(Span::styled(spinner.to_string(), spinner_style));
    }

    let scroll_badge = (hidden_above > 0).then(|| format!(" ↑ {hidden_above} more "));
    match (scroll_badge.as_deref(), right_hint.as_deref()) {
        (Some(badge), Some(hint)) => {
            let badge_w = UnicodeWidthStr::width(badge);
            let hint_w = UnicodeWidthStr::width(hint);
            let right_w = hint_w + 4;
            if w >= 2 + badge_w + 1 + right_w {
                let mid = w - 2 - badge_w - right_w;
                return Line::from(vec![
                    Span::styled("──", border_style),
                    Span::styled(badge.to_string(), border_style),
                    Span::styled(format!("{} ", "─".repeat(mid)), border_style),
                    Span::styled(hint.to_string(), right_style),
                    Span::styled(" ──", border_style),
                ]);
            }
        }
        (None, Some(hint)) => {
            let hint_w = UnicodeWidthStr::width(hint);
            if w >= hint_w + 6 {
                let leading = w - hint_w - 4;
                return Line::from(vec![
                    Span::styled(format!("{} ", "─".repeat(leading)), border_style),
                    Span::styled(hint.to_string(), right_style),
                    Span::styled(" ──", border_style),
                ]);
            }
        }
        _ => {}
    }

    if let Some(badge) = scroll_badge {
        let badge_w = UnicodeWidthStr::width(badge.as_str());
        if w >= badge_w + 4 {
            let leading = 2;
            let trailing = w - badge_w - leading;
            return Line::from(vec![
                Span::styled("─".repeat(leading), border_style),
                Span::styled(badge, border_style),
                Span::styled("─".repeat(trailing), border_style),
            ]);
        }
    }

    Line::from(Span::styled("─".repeat(w), border_style))
}

fn build_editor_bottom_border(
    width: u16,
    border_style: Style,
    hidden_below: usize,
) -> Line<'static> {
    let w = usize::from(width);
    if w == 0 {
        return Line::default();
    }
    if hidden_below > 0 {
        let badge = format!(" ↓ {hidden_below} more ");
        let badge_w = UnicodeWidthStr::width(badge.as_str());
        if w >= badge_w + 4 {
            let leading = 2;
            let trailing = w - badge_w - leading;
            return Line::from(vec![
                Span::styled("─".repeat(leading), border_style),
                Span::styled(badge, border_style),
                Span::styled("─".repeat(trailing), border_style),
            ]);
        }
    }
    Line::from(Span::styled("─".repeat(w), border_style))
}

pub(in crate::tui) fn context_window(app: &App) -> Option<u64> {
    app.model_specs
        .iter()
        .find(|spec| spec.provider.as_str() == app.provider && spec.id.as_str() == app.model)
        .map(|spec| spec.context_window)
}

pub(in crate::tui) fn draw_footer(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    app: &App,
    palette: UiPalette,
) {
    let active_theme = app.active_theme(palette.terminal_appearance);
    let tone = status_tone(app);
    let queued = app.queue.steering.len() + app.queue.follow_up.len();
    let ext_statuses = app.extension_surface.extension_statuses();
    let data = footer::FooterData {
        cwd: &app.cwd,
        git_branch: app.git_branch.as_deref(),
        session_name: app.session_name.as_deref(),
        usage: &app.session_usage,
        latest_cache_hit_rate: app.latest_cache_hit_rate,
        context_tokens: app.context_tokens,
        context_window: context_window(app),
        auto_compact_enabled: app.ui_settings.auto_compact,
        provider: &app.provider,
        model: &app.model,
        thinking: &app.thinking,
        model_specs: &app.model_specs,
        status: &app.status,
        status_is_error: tone == Color::Red,
        queued_count: queued,
        extension_statuses: &ext_statuses,
    };
    footer::draw_pi_footer(frame, area, &data, &active_theme);
}

pub(in crate::tui) fn status_tone(app: &App) -> Color {
    let status = app.status.to_ascii_lowercase();
    if status.starts_with("error") || status.contains("failed") || status.contains("provider error")
    {
        Color::Red
    } else if app.is_running || app.bash_line.is_some() || app.compacting {
        Color::Yellow
    } else {
        Color::Green
    }
}

#[cfg(test)]
pub(in crate::tui) fn input_cursor_position(input: &str, width: u16) -> (usize, usize) {
    use unicode_width::UnicodeWidthChar;
    let width = usize::from(width.max(1));
    let mut row = 0usize;
    let mut column = 0usize;
    for character in input.chars() {
        if character == '\n' {
            row = row.saturating_add(1);
            column = 0;
            continue;
        }
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0).max(1);
        if column.saturating_add(character_width) > width {
            row = row.saturating_add(1);
            column = 0;
        }
        column = column.saturating_add(character_width);
        if column >= width {
            row = row.saturating_add(column / width);
            column %= width;
        }
    }
    (row, column)
}

#[cfg(test)]
pub(in crate::tui) fn transcript_lines(items: &[TranscriptItem]) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            lines.push(Line::default());
        }
        lines.extend(transcript_item_lines(
            item,
            TerminalAppearance::Dark,
            0,
            false,
            0,
        ));
    }
    lines
}

pub(in crate::tui) struct RenderedTranscriptItem {
    pub(in crate::tui) lines: Vec<Line<'static>>,
    pub(in crate::tui) background: Option<Color>,
    pub(in crate::tui) links: Vec<crate::markdown::RenderedLink>,
    pub(in crate::tui) images: Vec<crate::markdown::RenderedImage>,
    pub(in crate::tui) tui_spots: Vec<pi_plugin::ratatui::TuiSpot>,
}

impl RenderedTranscriptItem {
    pub(in crate::tui) fn plain(lines: Vec<Line<'static>>, background: Option<Color>) -> Self {
        Self {
            lines,
            background,
            links: Vec::new(),
            images: Vec::new(),
            tui_spots: Vec::new(),
        }
    }
}

fn is_blank_line(line: &Line<'_>) -> bool {
    line.spans.iter().all(|s| s.content.trim().is_empty())
}

fn trim_blank_line_edges(mut lines: Vec<Line<'static>>) -> Vec<Line<'static>> {
    let start = lines.iter().take_while(|l| is_blank_line(l)).count();
    if start > 0 {
        lines.drain(..start);
    }
    while lines.last().is_some_and(is_blank_line) {
        lines.pop();
    }
    lines
}

#[allow(clippy::too_many_arguments)]
pub(in crate::tui) fn render_rich_transcript_item(
    app: &App,
    index: usize,
    item: &TranscriptItem,
    width: u16,
    appearance: TerminalAppearance,
    markdown_appearance: crate::markdown::Appearance,
    theme: &theme::Theme,
    _working_elapsed_seconds: u64,
) -> RenderedTranscriptItem {
    let pad = usize::from(app.ui_settings.output_pad);
    let width_usize = usize::from(width.max(1));
    let expand_hint = app.expand_key_hint();
    let md_theme = crate::markdown::MarkdownTheme::from_theme(theme);
    let hyperlinks = super::terminal::supports_osc8_hyperlinks();
    let code_indent = app.ui_settings.code_block_indent.as_str();
    let mermaid_mode = app.ui_settings.mermaid_mode;
    let show_images = app.ui_settings.show_images
        && super::extensions::ExtensionSurface::image_protocol_supported();
    match item {
        TranscriptItem::User(text) => {
            let has_md_mw = app.tui_registry.has_markdown_middleware();
            let tui_host = has_md_mw.then(|| {
                super::ratatui_host::CliTuiHost::new(
                    app,
                    theme,
                    appearance,
                    markdown_appearance,
                    None,
                )
            });
            let chip_prefix = format!("user:{index}");
            let rendered = crate::markdown::render_with_options(
                text,
                false,
                md_theme,
                crate::markdown::MarkdownRenderOptions {
                    width: Some(width_usize),
                    padding_x: pad,
                    padding_y: 1,
                    code_block_indent: code_indent,
                    default_style: Some(theme.fg(theme::FgToken::UserMessageText)),
                    hyperlinks,
                    mermaid_mode,
                    allow_mermaid: true,
                    show_images,
                    quantize_256: app.quantize_256,
                    ascii_only: app.ui_settings.presentation_icon_set
                        == pi_settings::PresentationIconSetSetting::Ascii,
                    tui_registry: has_md_mw.then_some(app.tui_registry.as_ref()),
                    tui_host: tui_host
                        .as_ref()
                        .map(|h| h as &dyn pi_plugin::ratatui::TuiHost),
                    chip_prefix: &chip_prefix,
                    hovered_spot: None,
                    ..Default::default()
                },
            );
            let lines = if rendered.lines.is_empty() {
                vec![Line::default(), Line::default(), Line::default()]
            } else {
                rendered.lines
            };
            RenderedTranscriptItem {
                lines,
                background: theme.bg_color(theme::BgToken::UserMessageBg),
                links: rendered.links,
                images: rendered.images,
                tui_spots: rendered.tui_spots,
            }
        }
        TranscriptItem::Notice(text)
        | TranscriptItem::Custom {
            fallback: text,
            message: false,
            ..
        } => {
            let mut lines = Vec::new();
            for raw in text.lines() {
                lines.push(Line::from(Span::styled(
                    raw.to_string(),
                    theme.fg(theme::FgToken::Dim),
                )));
            }
            if lines.is_empty() && !text.is_empty() {
                lines.push(Line::from(Span::styled(
                    text.clone(),
                    theme.fg(theme::FgToken::Dim),
                )));
            }
            let wrapped = crate::markdown::render::wrap_lines_with_padding(lines, width_usize, pad);
            RenderedTranscriptItem::plain(wrapped, None)
        }
        TranscriptItem::Tool { .. } => {
            let expanded = app.item_expanded(index);
            if app.tui_registry.has_tool_widget_renderers()
                && let Some(rendered) = super::ratatui_host::render_tool_via_registry(
                    app,
                    index,
                    width_usize,
                    expanded,
                    false,
                    appearance,
                    markdown_appearance,
                    theme,
                )
            {
                return rendered;
            }
            render_stock_tool_item(app, index, width_usize, expanded, false, theme)
        }
        TranscriptItem::Shell {
            command,
            output,
            excluded_from_context,
            state,
        } => {
            let card = tool_renderers::render_interactive_shell_card(
                command,
                output,
                *excluded_from_context,
                state,
                app.item_expanded(index),
                &expand_hint,
                pad,
                Some(width),
                app.animation_frame,
                theme,
            );
            RenderedTranscriptItem::plain(card.lines, card.background)
        }
        TranscriptItem::CompactionSummary {
            tokens_before,
            summary,
        } => render_custom_box_card(
            "[compaction]",
            &format!(
                "Compacted from {} tokens",
                format_with_commas(*tokens_before)
            ),
            Some(&format!(
                "**Compacted from {} tokens**\n\n{summary}",
                format_with_commas(*tokens_before)
            )),
            app.item_expanded(index),
            &expand_hint,
            pad,
            width_usize,
            code_indent,
            hyperlinks,
            mermaid_mode,
            show_images,
            theme,
        ),
        TranscriptItem::BranchSummary { summary } => render_custom_box_card(
            "[branch]",
            "Branch summary",
            Some(&format!("**Branch Summary**\n\n{summary}")),
            app.item_expanded(index),
            &expand_hint,
            pad,
            width_usize,
            code_indent,
            hyperlinks,
            mermaid_mode,
            show_images,
            theme,
        ),
        TranscriptItem::SkillInvocation { name, content } => render_skill_box_card(
            name,
            content,
            app.item_expanded(index),
            &expand_hint,
            pad,
            width_usize,
            code_indent,
            hyperlinks,
            show_images,
            theme,
        ),
        TranscriptItem::Custom { message: true, .. } => {
            if app.tui_registry.has_message_widget_renderers()
                && let Some(rendered) = super::ratatui_host::render_message_via_registry(
                    app,
                    index,
                    width_usize,
                    appearance,
                    markdown_appearance,
                    theme,
                )
            {
                return rendered;
            }
            render_stock_custom_message_item(app, index, width_usize, theme)
        }
        TranscriptItem::Assistant {
            text,
            thinking,
            segments,
            streaming,
            error,
        } => render_assistant_with_thinking_impl(
            Some((app, index, appearance, markdown_appearance)),
            text,
            thinking,
            segments,
            *streaming,
            error.as_deref(),
            app.thinking_hidden(index),
            &app.ui_settings.hidden_thinking_label,
            pad,
            Some(width_usize),
            code_indent,
            hyperlinks,
            mermaid_mode,
            show_images,
            theme,
            app.animation_frame,
        ),
    }
}

/// Stock tool renderer (presentation IR registry -> built-in card renderer), supporting both
/// framed transcript items and unframed inline bodies.
pub(in crate::tui) fn render_stock_tool_item(
    app: &App,
    index: usize,
    width: usize,
    expanded: bool,
    unframed: bool,
    theme: &theme::Theme,
) -> RenderedTranscriptItem {
    let Some(TranscriptItem::Tool {
        id,
        name,
        detail,
        input,
        output,
        render_result,
        state,
    }) = app.transcript.get(index)
    else {
        return RenderedTranscriptItem::plain(Vec::new(), None);
    };
    let pad = if unframed {
        0
    } else {
        usize::from(app.ui_settings.output_pad)
    };
    let expand_hint = app.expand_key_hint();
    let hyperlinks = super::terminal::supports_osc8_hyperlinks();
    let code_indent = app.ui_settings.code_block_indent.as_str();
    let mermaid_mode = app.ui_settings.mermaid_mode;
    let show_images = app.ui_settings.show_images
        && super::extensions::ExtensionSurface::image_protocol_supported();
    let parsed_args = input
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let elapsed_ms = app
        .tool_started_at
        .get(id)
        .map(|started| started.elapsed().as_secs_f64() * 1_000.0);

    if app.presenters.has_tool_presenter(name) {
        let is_pending = matches!(state, ToolState::Pending);
        let is_running = matches!(state, ToolState::Running);
        let is_error = matches!(state, ToolState::Failed(_));
        let error_message = match state {
            ToolState::Failed(msg) => Some(msg.as_str()),
            _ => None,
        };
        let duration_ms = render_result
            .as_ref()
            .and_then(|r| r.get("durationMs"))
            .and_then(serde_json::Value::as_f64)
            .or(elapsed_ms);
        let preview_value = app
            .tool_edit_previews
            .get(id)
            .and_then(|entry| entry.preview.as_ref())
            .map(|res| match res {
                Ok(diff) => serde_json::json!({ "diff": diff }),
                Err(err) => serde_json::json!({ "error": err }),
            });
        let preferences = app.ui_settings.presentation_preferences();
        let pres_ctx = pi_plugin::ToolPresentationContext {
            tool_call_id: id,
            tool_name: name,
            args: &parsed_args,
            fallback_detail: detail.as_deref(),
            fallback_output: output.as_deref(),
            render_result: render_result.as_ref(),
            preview: preview_value.as_ref(),
            is_pending,
            is_running,
            is_error,
            error_message,
            duration_ms,
            cwd: &app.cwd,
            expanded,
            expand_hint: &expand_hint,
            width,
            activities: &app.activities,
            preferences,
        };
        if let Some(mut doc) = app.presenters.present_tool(&pres_ctx) {
            if unframed {
                doc.frame = pi_plugin::FrameStyle::Plain;
                doc.icon = None;
            }
            let mut rendered = presentation::render_presentation(
                &doc,
                &presentation::PresentationRenderCtx {
                    pad,
                    width: width.max(1),
                    expand_hint: &expand_hint,
                    code_indent,
                    hyperlinks,
                    mermaid_mode,
                    show_images,
                    animation_frame: app.animation_frame,
                    preferences,
                    theme,
                },
            );
            if unframed {
                let leading_blank = rendered
                    .lines
                    .iter()
                    .take_while(|l| is_blank_line(l))
                    .count();
                rendered.lines = trim_blank_line_edges(rendered.lines);
                if leading_blank > 0 {
                    for link in &mut rendered.links {
                        link.line = link.line.saturating_sub(leading_blank);
                    }
                    for img in &mut rendered.images {
                        img.line = img.line.saturating_sub(leading_blank);
                    }
                    for spot in &mut rendered.tui_spots {
                        spot.line = spot.line.saturating_sub(leading_blank);
                    }
                }
                rendered.background = None;
            }
            return rendered;
        }
    }

    let width_u16 = u16::try_from(width.max(1)).unwrap_or(u16::MAX);
    let card = tool_renderers::render_tool_card_with_images(
        tool_renderers::ToolRenderInput {
            name,
            args: &parsed_args,
            fallback_output: output.as_deref(),
            render_result: render_result.as_ref(),
            state,
            expanded,
            expand_key_hint: &expand_hint,
            output_pad: pad,
            max_width: Some(width_u16),
            theme,
        },
        show_images,
    );
    if unframed {
        RenderedTranscriptItem {
            lines: trim_blank_line_edges(card.lines),
            background: None,
            links: Vec::new(),
            images: card.images,
            tui_spots: Vec::new(),
        }
    } else {
        RenderedTranscriptItem {
            lines: card.lines,
            background: card.background,
            links: Vec::new(),
            images: card.images,
            tui_spots: Vec::new(),
        }
    }
}

/// Stock custom-message renderer (presentation IR registry -> built-in box card).
pub(in crate::tui) fn render_stock_custom_message_item(
    app: &App,
    index: usize,
    width: usize,
    theme: &theme::Theme,
) -> RenderedTranscriptItem {
    let Some(TranscriptItem::Custom {
        entry,
        fallback,
        message: true,
    }) = app.transcript.get(index)
    else {
        return RenderedTranscriptItem::plain(Vec::new(), None);
    };
    let pad = usize::from(app.ui_settings.output_pad);
    let expand_hint = app.expand_key_hint();
    let hyperlinks = super::terminal::supports_osc8_hyperlinks();
    let code_indent = app.ui_settings.code_block_indent.as_str();
    let mermaid_mode = app.ui_settings.mermaid_mode;
    let show_images = app.ui_settings.show_images
        && super::extensions::ExtensionSurface::image_protocol_supported();
    let custom_type = entry
        .get("customType")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("custom");
    if app.presenters.has_message_presenter(custom_type) {
        let preferences = app.ui_settings.presentation_preferences();
        let pres_ctx = pi_plugin::MessagePresentationContext {
            custom_type,
            entry,
            fallback,
            expanded: app.item_expanded(index),
            expand_hint: &expand_hint,
            width,
            activities: &app.activities,
            preferences,
        };
        if let Some(doc) = app.presenters.present_custom_message(&pres_ctx) {
            return presentation::render_presentation(
                &doc,
                &presentation::PresentationRenderCtx {
                    pad,
                    width: width.max(1),
                    expand_hint: &expand_hint,
                    code_indent,
                    hyperlinks,
                    mermaid_mode,
                    show_images,
                    animation_frame: app.animation_frame,
                    preferences,
                    theme,
                },
            );
        }
    }
    let body = fallback
        .strip_prefix(&format!("[{custom_type}]\n"))
        .unwrap_or(fallback);
    render_always_open_custom_card(
        &format!("[{custom_type}]"),
        body,
        pad,
        width,
        code_indent,
        hyperlinks,
        show_images,
        theme,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn render_assistant_with_thinking(
    text: &str,
    thinking: &str,
    segments: &[super::transcript::AssistantSegment],
    streaming: bool,
    error: Option<&str>,
    hide_thinking: bool,
    hidden_thinking_label: &str,
    pad: usize,
    width: Option<usize>,
    code_indent: &str,
    hyperlinks: bool,
    mermaid_mode: pi_settings::MermaidModeSetting,
    show_images: bool,
    theme: &theme::Theme,
    animation_frame: usize,
) -> RenderedTranscriptItem {
    render_assistant_with_thinking_impl(
        None,
        text,
        thinking,
        segments,
        streaming,
        error,
        hide_thinking,
        hidden_thinking_label,
        pad,
        width,
        code_indent,
        hyperlinks,
        mermaid_mode,
        show_images,
        theme,
        animation_frame,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_assistant_with_thinking_impl(
    app_ctx: Option<(&App, usize, TerminalAppearance, crate::markdown::Appearance)>,
    text: &str,
    thinking: &str,
    segments: &[super::transcript::AssistantSegment],
    streaming: bool,
    error: Option<&str>,
    hide_thinking: bool,
    hidden_thinking_label: &str,
    pad: usize,
    width: Option<usize>,
    code_indent: &str,
    hyperlinks: bool,
    mermaid_mode: pi_settings::MermaidModeSetting,
    show_images: bool,
    theme: &theme::Theme,
    animation_frame: usize,
) -> RenderedTranscriptItem {
    use super::transcript::AssistantSegment;
    let md_theme = crate::markdown::MarkdownTheme::from_theme(theme);
    let thinking_style = theme
        .fg(theme::FgToken::ThinkingText)
        .add_modifier(Modifier::ITALIC);
    let pad_str = " ".repeat(pad);

    let fallback_segments;
    let ordered: &[AssistantSegment] = if !segments.is_empty() {
        segments
    } else {
        let mut built = Vec::new();
        if !thinking.trim().is_empty() {
            built.push(AssistantSegment::Thinking(thinking.trim().to_string()));
        }
        if !text.trim().is_empty() {
            built.push(AssistantSegment::Text(text.trim().to_string()));
        }
        fallback_segments = built;
        &fallback_segments
    };

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut links: Vec<crate::markdown::RenderedLink> = Vec::new();
    let mut images: Vec<crate::markdown::RenderedImage> = Vec::new();
    let mut tui_spots: Vec<pi_plugin::ratatui::TuiSpot> = Vec::new();

    for segment in ordered {
        match segment {
            AssistantSegment::Thinking(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if hide_thinking {
                    let label = hidden_thinking_label.trim();
                    if label.is_empty() {
                        continue;
                    }
                    if !lines.is_empty() {
                        lines.push(Line::default());
                    }
                    lines.push(Line::from(vec![
                        Span::raw(pad_str.clone()),
                        Span::styled(label.to_string(), thinking_style),
                    ]));
                } else {
                    if !lines.is_empty() {
                        lines.push(Line::default());
                    }
                    let offset = lines.len();
                    let rendered = crate::markdown::render_with_options(
                        trimmed,
                        streaming,
                        md_theme,
                        crate::markdown::MarkdownRenderOptions {
                            width,
                            padding_x: pad,
                            padding_y: 0,
                            code_block_indent: code_indent,
                            default_style: Some(thinking_style),
                            hyperlinks,
                            mermaid_mode: pi_settings::MermaidModeSetting::Off,
                            allow_mermaid: false,
                            show_images: false,
                            ascii_only: app_ctx.is_some_and(|(app, ..)| {
                                app.ui_settings.presentation_icon_set
                                    == pi_settings::PresentationIconSetSetting::Ascii
                            }),
                            ..Default::default()
                        },
                    );
                    for mut link in rendered.links {
                        link.line += offset;
                        links.push(link);
                    }
                    for mut image in rendered.images {
                        image.line += offset;
                        images.push(image);
                    }
                    lines.extend(rendered.lines);
                }
            }
            AssistantSegment::Text(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if !lines.is_empty() {
                    lines.push(Line::default());
                }
                let offset = lines.len();
                let (tui_registry, tui_host, quantize_256, chip_prefix, hovered_spot) =
                    if let Some((app, idx, appearance, md_app)) = app_ctx {
                        let has_md = app.tui_registry.has_markdown_middleware();
                        (
                            has_md.then_some(app.tui_registry.as_ref()),
                            has_md.then(|| {
                                super::ratatui_host::CliTuiHost::new(
                                    app, theme, appearance, md_app, None,
                                )
                            }),
                            app.quantize_256,
                            format!("msg:{idx}"),
                            None,
                        )
                    } else {
                        (None, None, false, "md".to_string(), None)
                    };
                let rendered = crate::markdown::render_with_options(
                    trimmed,
                    streaming,
                    md_theme,
                    crate::markdown::MarkdownRenderOptions {
                        width,
                        padding_x: pad,
                        padding_y: 0,
                        code_block_indent: code_indent,
                        default_style: None,
                        hyperlinks,
                        mermaid_mode,
                        allow_mermaid: true,
                        show_images,
                        quantize_256,
                        ascii_only: app_ctx.is_some_and(|(app, ..)| {
                            app.ui_settings.presentation_icon_set
                                == pi_settings::PresentationIconSetSetting::Ascii
                        }),
                        tui_registry,
                        tui_host: tui_host
                            .as_ref()
                            .map(|h| h as &dyn pi_plugin::ratatui::TuiHost),
                        chip_prefix: &chip_prefix,
                        hovered_spot,
                        ..Default::default()
                    },
                );
                for mut link in rendered.links {
                    link.line += offset;
                    links.push(link);
                }
                for mut image in rendered.images {
                    image.line += offset;
                    images.push(image);
                }
                for mut spot in rendered.tui_spots {
                    spot.line += offset;
                    tui_spots.push(spot);
                }
                lines.extend(rendered.lines);
            }
        }
    }

    if lines.is_empty() && streaming && error.is_none() {
        lines.push(working_status_line(theme, animation_frame, pad));
    }

    if let Some(err) = error {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        let err_lines = vec![Line::from(Span::styled(
            err.to_string(),
            theme.fg(theme::FgToken::Error),
        ))];
        if let Some(w) = width {
            lines.extend(crate::markdown::render::wrap_lines_with_padding(
                err_lines, w, pad,
            ));
        } else {
            lines.push(Line::from(vec![
                Span::raw(pad_str),
                Span::styled(err.to_string(), theme.fg(theme::FgToken::Error)),
            ]));
        }
    }

    RenderedTranscriptItem {
        lines,
        background: None,
        links,
        images,
        tui_spots,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_custom_box_card(
    badge: &str,
    collapsed_summary: &str,
    expanded_markdown: Option<&str>,
    expanded: bool,
    expand_hint: &str,
    pad: usize,
    width: usize,
    code_indent: &str,
    hyperlinks: bool,
    mermaid_mode: pi_settings::MermaidModeSetting,
    show_images: bool,
    theme: &theme::Theme,
) -> RenderedTranscriptItem {
    let pad_str = " ".repeat(pad);
    let md_theme = crate::markdown::MarkdownTheme::from_theme(theme);
    let mut lines = vec![
        Line::default(),
        Line::from(vec![
            Span::raw(pad_str.clone()),
            Span::styled(
                badge.to_string(),
                theme
                    .fg(theme::FgToken::CustomMessageLabel)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::default(),
    ];
    let mut links = Vec::new();
    let mut images = Vec::new();
    if expanded && let Some(md) = expanded_markdown {
        let offset = lines.len();
        let rendered = crate::markdown::render_with_options(
            md,
            false,
            md_theme,
            crate::markdown::MarkdownRenderOptions {
                width: Some(width),
                padding_x: pad,
                padding_y: 0,
                code_block_indent: code_indent,
                default_style: Some(theme.fg(theme::FgToken::CustomMessageText)),
                hyperlinks,
                mermaid_mode,
                allow_mermaid: true,
                show_images,
                ..Default::default()
            },
        );
        for mut link in rendered.links {
            link.line += offset;
            links.push(link);
        }
        for mut image in rendered.images {
            image.line += offset;
            images.push(image);
        }
        lines.extend(rendered.lines);
    } else {
        let collapsed = vec![Line::from(vec![
            Span::styled(
                format!("{collapsed_summary} ("),
                theme.fg(theme::FgToken::CustomMessageText),
            ),
            Span::styled(expand_hint.to_string(), theme.fg(theme::FgToken::Dim)),
            Span::styled(" to expand)", theme.fg(theme::FgToken::CustomMessageText)),
        ])];
        lines.extend(crate::markdown::render::wrap_lines_with_padding(
            collapsed, width, pad,
        ));
    }
    lines.push(Line::default());
    RenderedTranscriptItem {
        lines,
        background: theme.bg_color(theme::BgToken::CustomMessageBg),
        links,
        images,
        tui_spots: Vec::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn render_skill_box_card(
    name: &str,
    content: &str,
    expanded: bool,
    expand_hint: &str,
    pad: usize,
    width: usize,
    code_indent: &str,
    hyperlinks: bool,
    show_images: bool,
    theme: &theme::Theme,
) -> RenderedTranscriptItem {
    let pad_str = " ".repeat(pad);
    let md_theme = crate::markdown::MarkdownTheme::from_theme(theme);
    let mut lines = vec![Line::default()];
    let mut links = Vec::new();
    let mut images = Vec::new();
    if expanded {
        lines.push(Line::from(vec![
            Span::raw(pad_str),
            Span::styled(
                "[skill]",
                theme
                    .fg(theme::FgToken::CustomMessageLabel)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
        let md = format!("**{name}**\n\n{content}");
        let offset = lines.len();
        let rendered = crate::markdown::render_with_options(
            &md,
            false,
            md_theme,
            crate::markdown::MarkdownRenderOptions {
                width: Some(width),
                padding_x: pad,
                padding_y: 0,
                code_block_indent: code_indent,
                default_style: Some(theme.fg(theme::FgToken::CustomMessageText)),
                hyperlinks,
                show_images,
                ..Default::default()
            },
        );
        for mut link in rendered.links {
            link.line += offset;
            links.push(link);
        }
        for mut image in rendered.images {
            image.line += offset;
            images.push(image);
        }
        lines.extend(rendered.lines);
    } else {
        let collapsed = vec![Line::from(vec![
            Span::styled(
                "[skill] ",
                theme
                    .fg(theme::FgToken::CustomMessageLabel)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                name.to_string(),
                theme.fg(theme::FgToken::CustomMessageText),
            ),
            Span::styled(
                format!(" ({expand_hint} to expand)"),
                theme.fg(theme::FgToken::Dim),
            ),
        ])];
        lines.extend(crate::markdown::render::wrap_lines_with_padding(
            collapsed, width, pad,
        ));
    }
    lines.push(Line::default());
    RenderedTranscriptItem {
        lines,
        background: theme.bg_color(theme::BgToken::CustomMessageBg),
        links,
        images,
        tui_spots: Vec::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn render_always_open_custom_card(
    badge: &str,
    body: &str,
    pad: usize,
    width: usize,
    code_indent: &str,
    hyperlinks: bool,
    show_images: bool,
    theme: &theme::Theme,
) -> RenderedTranscriptItem {
    let pad_str = " ".repeat(pad);
    let md_theme = crate::markdown::MarkdownTheme::from_theme(theme);
    let mut lines = vec![
        Line::default(),
        Line::from(vec![
            Span::raw(pad_str),
            Span::styled(
                badge.to_string(),
                theme
                    .fg(theme::FgToken::CustomMessageLabel)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
    ];
    let mut links = Vec::new();
    let mut images = Vec::new();
    if !body.trim().is_empty() {
        lines.push(Line::default());
        let offset = lines.len();
        let rendered = crate::markdown::render_with_options(
            body,
            false,
            md_theme,
            crate::markdown::MarkdownRenderOptions {
                width: Some(width),
                padding_x: pad,
                padding_y: 0,
                code_block_indent: code_indent,
                default_style: Some(theme.fg(theme::FgToken::CustomMessageText)),
                hyperlinks,
                show_images,
                ..Default::default()
            },
        );
        for mut link in rendered.links {
            link.line += offset;
            links.push(link);
        }
        for mut image in rendered.images {
            image.line += offset;
            images.push(image);
        }
        lines.extend(rendered.lines);
    }
    lines.push(Line::default());
    RenderedTranscriptItem {
        lines,
        background: theme.bg_color(theme::BgToken::CustomMessageBg),
        links,
        images,
        tui_spots: Vec::new(),
    }
}

fn format_with_commas(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
pub(in crate::tui) fn transcript_item_lines(
    item: &TranscriptItem,
    terminal_appearance: TerminalAppearance,
    animation_frame: usize,
    tools_expanded: bool,
    _working_elapsed_seconds: u64,
) -> Vec<Line<'static>> {
    let theme = theme::Theme::system(terminal_appearance);
    let mut lines = Vec::new();
    match item {
        TranscriptItem::User(text) => {
            let rendered = crate::markdown::render_with_options(
                text,
                false,
                crate::markdown::MarkdownTheme::from_theme(&theme),
                crate::markdown::MarkdownRenderOptions {
                    padding_x: 1,
                    padding_y: 1,
                    default_style: Some(theme.fg(theme::FgToken::UserMessageText)),
                    ..Default::default()
                },
            );
            lines.extend(rendered.lines);
        }
        TranscriptItem::Notice(text)
        | TranscriptItem::Custom {
            fallback: text,
            message: false,
            ..
        } => {
            push_plain_text(&mut lines, text, " ");
            for line in &mut lines {
                for span in &mut line.spans {
                    span.style = theme.fg(theme::FgToken::Dim);
                }
            }
        }
        TranscriptItem::Custom {
            fallback,
            message: true,
            ..
        } => {
            push_plain_text(&mut lines, fallback, " ");
            for line in &mut lines {
                for span in &mut line.spans {
                    span.style = theme.fg(theme::FgToken::Dim);
                }
            }
        }
        TranscriptItem::Assistant {
            text,
            thinking,
            segments,
            streaming,
            error,
        } => {
            let rendered = render_assistant_with_thinking(
                text,
                thinking,
                segments,
                *streaming,
                error.as_deref(),
                false,
                "Thinking...",
                1,
                None,
                "  ",
                false,
                pi_settings::MermaidModeSetting::Off,
                false,
                &theme,
                animation_frame,
            );
            lines.extend(rendered.lines);
        }
        TranscriptItem::Tool {
            id,
            name,
            detail,
            input,
            output,
            render_result,
            state,
        } => {
            let parsed_args = input
                .as_deref()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            let presenters = pi_coding::builtin_tool_presenters();
            if presenters.has_tool_presenter(name) {
                let empty_activities = pi_plugin::EmptyActivityLookup;
                let preferences = pi_plugin::PresentationPreferences::default();
                let pres_ctx = pi_plugin::ToolPresentationContext {
                    tool_call_id: id,
                    tool_name: name,
                    args: &parsed_args,
                    fallback_detail: detail.as_deref(),
                    fallback_output: output.as_deref(),
                    render_result: render_result.as_ref(),
                    preview: None,
                    is_pending: matches!(state, ToolState::Pending),
                    is_running: matches!(state, ToolState::Running),
                    is_error: matches!(state, ToolState::Failed(_)),
                    error_message: match state {
                        ToolState::Failed(msg) => Some(msg.as_str()),
                        _ => None,
                    },
                    duration_ms: render_result
                        .as_ref()
                        .and_then(|r| r.get("durationMs"))
                        .and_then(serde_json::Value::as_f64),
                    cwd: ".",
                    expanded: tools_expanded,
                    expand_hint: "ctrl+o",
                    width: 80,
                    activities: &empty_activities,
                    preferences,
                };
                if let Some(doc) = presenters.present_tool(&pres_ctx) {
                    let rendered = presentation::render_presentation(
                        &doc,
                        &presentation::PresentationRenderCtx {
                            pad: 1,
                            width: 80,
                            expand_hint: "ctrl+o",
                            code_indent: "  ",
                            hyperlinks: false,
                            mermaid_mode: pi_settings::MermaidModeSetting::Off,
                            show_images: false,
                            animation_frame,
                            preferences,
                            theme: &theme,
                        },
                    );
                    lines.extend(rendered.lines);
                    return lines;
                }
            }
            let card = tool_renderers::render_tool_card(tool_renderers::ToolRenderInput {
                name,
                args: &parsed_args,
                fallback_output: output.as_deref(),
                render_result: render_result.as_ref(),
                state,
                expanded: tools_expanded,
                expand_key_hint: "ctrl+o",
                output_pad: 1,
                max_width: None,
                theme: &theme,
            });
            lines.extend(card.lines);
        }
        TranscriptItem::Shell {
            command,
            output,
            excluded_from_context,
            state,
        } => {
            let card = tool_renderers::render_interactive_shell_card(
                command,
                output,
                *excluded_from_context,
                state,
                tools_expanded,
                "ctrl+o",
                1,
                None,
                animation_frame,
                &theme,
            );
            lines.extend(card.lines);
        }
        TranscriptItem::CompactionSummary {
            tokens_before,
            summary,
        } => {
            let card = render_custom_box_card(
                "[compaction]",
                &format!(
                    "Compacted from {} tokens",
                    format_with_commas(*tokens_before)
                ),
                Some(&format!(
                    "**Compacted from {} tokens**\n\n{summary}",
                    format_with_commas(*tokens_before)
                )),
                tools_expanded,
                "ctrl+o",
                1,
                80,
                "  ",
                false,
                pi_settings::MermaidModeSetting::Off,
                false,
                &theme,
            );
            lines.extend(card.lines);
        }
        TranscriptItem::BranchSummary { summary } => {
            let card = render_custom_box_card(
                "[branch]",
                "Branch summary",
                Some(&format!("**Branch Summary**\n\n{summary}")),
                tools_expanded,
                "ctrl+o",
                1,
                80,
                "  ",
                false,
                pi_settings::MermaidModeSetting::Off,
                false,
                &theme,
            );
            lines.extend(card.lines);
        }
        TranscriptItem::SkillInvocation { name, content } => {
            let card = render_skill_box_card(
                name,
                content,
                tools_expanded,
                "ctrl+o",
                1,
                80,
                "  ",
                false,
                false,
                &theme,
            );
            lines.extend(card.lines);
        }
    }
    lines
}

#[cfg(test)]
pub(in crate::tui) fn push_plain_text(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    prefix: &'static str,
) {
    lines.extend(
        text.lines()
            .map(|line| Line::from(vec![Span::raw(prefix), Span::raw(line.to_string())])),
    );
}

#[cfg(test)]
pub(in crate::tui) fn render_assistant_markdown(
    text: &str,
    streaming: bool,
    terminal_appearance: TerminalAppearance,
    animation_frame: usize,
) -> Vec<Line<'static>> {
    let theme = theme::Theme::system(terminal_appearance);
    render_assistant_with_thinking(
        text,
        "",
        &[],
        streaming,
        None,
        false,
        "Thinking...",
        1,
        None,
        "  ",
        false,
        pi_settings::MermaidModeSetting::Off,
        false,
        &theme,
        animation_frame,
    )
    .lines
}

pub(in crate::tui) fn working_status_line(
    theme: &theme::Theme,
    animation_frame: usize,
    pad: usize,
) -> Line<'static> {
    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let spinner = SPINNER[animation_frame % SPINNER.len()];
    let mut spans = Vec::new();
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    spans.push(Span::styled(
        format!("{spinner} "),
        theme.fg(theme::FgToken::Accent),
    ));
    spans.push(Span::styled("Working", theme.fg(theme::FgToken::Muted)));
    Line::from(spans)
}

fn working_status_line_for_app(app: &App, theme: &theme::Theme, pad: usize) -> Line<'static> {
    let mut line = working_status_line(theme, app.animation_frame, pad);
    if let Some(summary) = app.activities.active_border_summary(2) {
        let word = summary.kind_word();
        line.spans.push(Span::styled(
            format!(" · {} {word} ({})", summary.count, summary.detail),
            theme.fg(theme::FgToken::Dim),
        ));
    }
    line
}

pub(in crate::tui) fn format_elapsed_compact(elapsed_seconds: u64) -> String {
    if elapsed_seconds < 60 {
        return format!("{elapsed_seconds}s");
    }
    if elapsed_seconds < 3600 {
        return format!("{}m {:02}s", elapsed_seconds / 60, elapsed_seconds % 60);
    }
    format!(
        "{}h {:02}m {:02}s",
        elapsed_seconds / 3600,
        (elapsed_seconds % 3600) / 60,
        elapsed_seconds % 60
    )
}

pub(in crate::tui) fn extension_surface_areas(
    root: Rect,
    app: &App,
) -> Vec<pi_plugin::UiSurfaceArea> {
    use pi_plugin::UiRegionPlacement as P;
    let areas = extension_areas(root, app);
    [
        (P::Header, areas.header),
        (P::AboveEditor, areas.above_editor),
        (P::Editor, areas.composer),
        (P::BelowEditor, areas.below_editor),
        (P::Footer, areas.footer),
    ]
    .into_iter()
    .map(|(placement, area)| pi_plugin::UiSurfaceArea {
        placement,
        row: area.y,
        column: area.x,
        width: area.width,
        height: area.height,
    })
    .collect()
}

fn extension_areas(root: Rect, app: &App) -> UiAreas {
    use pi_plugin::UiRegionPlacement as P;
    use pi_plugin::ratatui::TuiRegionPlacement as RP;
    let ui = &app.extension_surface;
    let max_region = root.height / 3;
    let editor = ui.height(P::Editor, root.height.saturating_sub(2));
    let ext_header = ui.height(P::Header, max_region);
    let tui_header = super::ratatui_host::tui_regions_height(
        app,
        RP::Header,
        root.width,
        max_region.saturating_sub(ext_header),
    );
    let header = ext_header.saturating_add(tui_header);
    let ext_above = ui.height(P::AboveEditor, max_region);
    let tui_above = super::ratatui_host::tui_regions_height(
        app,
        RP::AboveEditor,
        root.width,
        max_region.saturating_sub(ext_above),
    );
    let above = ext_above.saturating_add(tui_above);
    let ext_below = ui.height(P::BelowEditor, max_region);
    let tui_below = super::ratatui_host::tui_regions_height(
        app,
        RP::BelowEditor,
        root.width,
        max_region.saturating_sub(ext_below),
    );
    let below = ext_below.saturating_add(tui_below);
    let tui_footer =
        super::ratatui_host::tui_regions_height(app, RP::Footer, root.width, max_region);
    let footer = if ui.has_custom_footer() {
        ui.height(P::Footer, max_region).max(1)
    } else if tui_footer > 0 {
        let extra_err = u16::from(has_host_error_status(app));
        tui_footer
            .saturating_add(extra_err)
            .min(max_region.max(tui_footer))
    } else {
        let ext_statuses = ui.extension_statuses();
        footer::footer_line_count(
            !ext_statuses.is_empty() || footer::has_transient_status(&app.status, 0),
            root.height,
        )
    };
    let composer = if editor > 0 {
        editor.max(3)
    } else {
        let editor_pad = u16::from(app.ui_settings.editor_padding_x);
        let content_width = root
            .width
            .saturating_sub(editor_pad.saturating_mul(2))
            .max(1);
        let max_editor_rows = ((f32::from(root.height) * 0.3).floor() as u16).max(5);
        let cursor_row = app.input.visual_max_row(content_width);
        u16::try_from(cursor_row.saturating_add(1))
            .unwrap_or(max_editor_rows)
            .clamp(1, max_editor_rows)
            .saturating_add(2)
    };
    let suggestions = cached_suggestions_for_app(app);
    let context = if editor == 0 {
        suggestions
            .len()
            .max(app.queue.steering.len() + app.queue.follow_up.len())
            .min(5) as u16
    } else {
        0
    };
    let areas = if app.fullscreen {
        Layout::vertical([
            Constraint::Length(header),
            Constraint::Min(0),
            Constraint::Length(above),
            Constraint::Length(context),
            Constraint::Length(composer),
            Constraint::Length(below),
            Constraint::Length(footer),
        ])
        .split(root)
    } else {
        let transcript = desired_transcript_height(app, root.width, horizontal_gutter(root.width))
            .min(
                root.height
                    .saturating_sub(header + above + below + footer + composer + context),
            );
        Layout::vertical([
            Constraint::Length(header),
            Constraint::Length(transcript),
            Constraint::Length(above),
            Constraint::Length(context),
            Constraint::Length(composer),
            Constraint::Length(below),
            Constraint::Length(footer),
            Constraint::Min(0),
        ])
        .split(root)
    };
    UiAreas {
        header: areas[0],
        transcript: areas[1],
        above_editor: areas[2],
        context: areas[3],
        composer: areas[4],
        below_editor: areas[5],
        footer: areas[6],
        gutter: horizontal_gutter(root.width),
        ime_cursor: None,
    }
}
fn draw_extension_layout(frame: &mut ratatui::Frame<'_>, app: &App, palette: UiPalette) -> UiAreas {
    use pi_plugin::UiRegionPlacement as P;
    use pi_plugin::ratatui::TuiRegionPlacement as RP;
    let mut areas = extension_areas(frame.area(), app);
    let ui = &app.extension_surface;
    // Shared Rect priority arbitration between JS ExtensionSurface and Rust TuiRegionWidget.
    let ext_header_h = ui.height(P::Header, areas.header.height);
    if ext_header_h > 0 {
        ui.draw_regions(
            frame,
            P::Header,
            Rect::new(
                areas.header.x,
                areas.header.y,
                areas.header.width,
                ext_header_h,
            ),
        );
    }
    if areas.header.height > ext_header_h {
        let tui_rect = Rect::new(
            areas.header.x,
            areas.header.y.saturating_add(ext_header_h),
            areas.header.width,
            areas.header.height.saturating_sub(ext_header_h),
        );
        super::ratatui_host::draw_tui_regions(app, RP::Header, tui_rect, frame.buffer_mut());
    }
    draw_transcript(frame, areas.transcript, app, areas.gutter, palette);
    let ext_above_h = ui.height(P::AboveEditor, areas.above_editor.height);
    if ext_above_h > 0 {
        ui.draw_regions(
            frame,
            P::AboveEditor,
            Rect::new(
                areas.above_editor.x,
                areas.above_editor.y,
                areas.above_editor.width,
                ext_above_h,
            ),
        );
    }
    if areas.above_editor.height > ext_above_h {
        let tui_rect = Rect::new(
            areas.above_editor.x,
            areas.above_editor.y.saturating_add(ext_above_h),
            areas.above_editor.width,
            areas.above_editor.height.saturating_sub(ext_above_h),
        );
        super::ratatui_host::draw_tui_regions(app, RP::AboveEditor, tui_rect, frame.buffer_mut());
    }
    draw_context_panel(
        frame,
        areas.context,
        app,
        &cached_suggestions_for_app(app),
        palette,
    );
    let composer_cursor = if ui.height(P::Editor, frame.area().height) > 0 {
        ui.draw_regions(frame, P::Editor, areas.composer);
        // Extension-provided editors (e.g. Starline CustomEditor) render through P::Editor rather
        // than draw_composer_with_cursor; apply the same wide-CJK trailing-cell rewrite guard
        // only when double-width glyphs are present (or on the cleanup frame after deletion), so
        // ASCII typing and idle frames keep full Ratatui buffer diffing.
        let has_wide = buffer_area_has_wide_glyph(frame.buffer_mut(), areas.composer);
        let prev_had_wide = app.composer_had_wide_glyphs.replace(has_wide);
        if has_wide || prev_had_wide {
            force_update_non_trailing_cells(frame.buffer_mut(), areas.composer);
        }
        None
    } else {
        draw_composer_with_cursor(frame, areas.composer, app, palette)
    };
    let ext_below_h = ui.height(P::BelowEditor, areas.below_editor.height);
    if ext_below_h > 0 {
        ui.draw_regions(
            frame,
            P::BelowEditor,
            Rect::new(
                areas.below_editor.x,
                areas.below_editor.y,
                areas.below_editor.width,
                ext_below_h,
            ),
        );
    }
    if areas.below_editor.height > ext_below_h {
        let tui_rect = Rect::new(
            areas.below_editor.x,
            areas.below_editor.y.saturating_add(ext_below_h),
            areas.below_editor.width,
            areas.below_editor.height.saturating_sub(ext_below_h),
        );
        super::ratatui_host::draw_tui_regions(app, RP::BelowEditor, tui_rect, frame.buffer_mut());
    }
    if ui.has_custom_footer() {
        ui.draw_regions(frame, P::Footer, areas.footer);
    } else {
        draw_effective_footer(frame, areas.footer, app, palette);
    }
    ui.draw_overlays(frame);
    areas.ime_cursor = if ui.has_focused_region() {
        ui.ime_cursor_position()
    } else {
        composer_cursor
    };
    areas
}
