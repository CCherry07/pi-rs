//! Pure Ratatui layout calculation and widget rendering for the interactive TUI.

use std::path::Path;

use pi_coding::ProjectTrustOption;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
    Widget, Wrap,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::bottom_pane::draw_bottom_pane_view;
use super::components::SelectionList;
use super::layout_cache::{cached_transcript_layout, desired_transcript_height};
use super::session_catalog::compact_path;
use super::slash_commands::{
    CommandSuggestion, command_query, completion_panel_visible, model_query, resume_query,
    suggestions_for_app,
};
use super::state::App;
use super::terminal::{
    TerminalAppearance, UiPalette, markdown_theme, markdown_theme_for, selection_background,
};
use super::text_selection::ScreenTextSurface;
use super::transcript::{TranscriptItem, truncate_end, truncate_start};
use super::{COMPOSER_TEXT_OFFSET, STATUS_DOT, footer, theme, tool_renderers};

const STARTUP_CARD_WIDTH: u16 = 54;
const STARTUP_CARD_MIN_WIDTH: u16 = 36;
const STARTUP_CARD_TOP_MARGIN: u16 = 1;
const STARTUP_CARD_TRAILING_HEIGHT: u16 = 2;
const JS_EXTENSIONS_LABEL: &str = " js extensions:  ";
const RUST_PLUGINS_LABEL: &str = " rust plugins:   ";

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
}

pub(in crate::tui) fn startup_header_height(app: &App, width: u16, gutter: u16) -> u16 {
    let content_width = width.saturating_sub(gutter.saturating_mul(2));
    if content_width < STARTUP_CARD_MIN_WIDTH {
        2
    } else {
        STARTUP_CARD_TOP_MARGIN
            .saturating_add(startup_card_height(
                app,
                content_width.min(STARTUP_CARD_WIDTH),
            ))
            .saturating_add(STARTUP_CARD_TRAILING_HEIGHT)
    }
}

pub(in crate::tui) fn composer_embeds_working(app: &App) -> bool {
    app.trust_prompt.is_none()
        && app.active_bottom_view().is_none()
        && app
            .extension_surface
            .height(pi_plugin::UiRegionPlacement::Editor, 100)
            == 0
}

pub(in crate::tui) fn ui_areas(root: Rect, app: &App) -> UiAreas {
    if root.is_empty() {
        return UiAreas::default();
    }

    let gutter = horizontal_gutter(root.width);
    if let Some(view) = app.active_bottom_view() {
        let item_count = view.item_count(app);
        let desired_view_height = u16::try_from(item_count.clamp(1, 10))
            .unwrap_or(10)
            .saturating_add(5)
            .min(root.height);
        let transcript_height = desired_transcript_height(app, root.width, gutter)
            .min(root.height.saturating_sub(desired_view_height));
        let areas = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(transcript_height),
                Constraint::Length(desired_view_height),
                Constraint::Min(0),
            ])
            .split(root);
        return UiAreas {
            transcript: areas[0],
            composer: areas[1],
            gutter,
            ..UiAreas::default()
        };
    }
    if app.extension_surface.has_regions() {
        return extension_areas(root, app);
    }
    let content_width = root
        .width
        .saturating_sub(COMPOSER_TEXT_OFFSET.saturating_add(1))
        .max(1);
    let input = app.input.text();
    let (cursor_row, _) = input_cursor_position(&input, content_width);
    let desired_composer_height = u16::try_from(cursor_row.saturating_add(1).clamp(1, 5))
        .unwrap_or(5)
        .saturating_add(2);
    let suggestions = suggestions_for_app(app);
    let queue_count = app.queue.steering.len() + app.queue.follow_up.len();
    let has_completion_panel = completion_panel_visible(app);
    let footer_height = if has_completion_panel {
        0
    } else {
        footer::footer_line_count(
            footer::has_transient_status(&app.status, queue_count),
            root.height,
        )
    };
    let available_after_chrome = root.height.saturating_sub(footer_height);
    let composer_height = desired_composer_height
        .min(available_after_chrome.saturating_sub(1))
        .max(available_after_chrome.min(3));
    let context_count = if suggestions.is_empty() && has_completion_panel {
        1
    } else if suggestions.is_empty() {
        queue_count.min(5)
    } else {
        suggestions.len().min(8)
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
    let transcript_height =
        desired_transcript_height(app, root.width, gutter).min(transcript_budget);
    let areas = if has_completion_panel {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(transcript_height),
                Constraint::Length(composer_height),
                Constraint::Length(context_height),
                Constraint::Length(0),
                Constraint::Min(0),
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
    let root = frame.area();
    app.appearance.set(palette.terminal_appearance);
    app.has_terminal_background.set(palette.has_background());
    let effective_appearance = app.effective_appearance();
    let palette =
        palette.with_effective_appearance(effective_appearance, app.theme_override.is_some());
    app.extension_surface.set_palette(palette);
    if root.is_empty() {
        return UiAreas::default();
    }
    let rendered_areas = if let Some(prompt) = &app.trust_prompt {
        draw_project_trust_prompt(frame, &prompt.cwd, &prompt.options, prompt.selected);
        UiAreas::default()
    } else if app.extension_surface.has_regions() && app.active_bottom_view().is_none() {
        draw_extension_layout(frame, app, palette)
    } else {
        let areas = ui_areas(root, app);
        let suggestions = suggestions_for_app(app);

        draw_transcript(frame, areas.transcript, app, areas.gutter, palette);
        if let Some(view) = app.active_bottom_view() {
            draw_bottom_pane_view(frame, areas.composer, app, view, palette);
        } else {
            draw_composer(frame, areas.composer, app, palette);
            if !areas.context.is_empty() {
                draw_context_panel(frame, areas.context, app, &suggestions, palette);
            }
            if !areas.footer.is_empty() {
                draw_footer(frame, areas.footer, app, palette);
            }
        }
        areas
    };

    if let Some(selection) = app.screen_selection {
        let surface = ScreenTextSurface::capture(frame.buffer_mut());
        surface.paint(
            frame.buffer_mut(),
            selection,
            selection_background(palette.terminal_appearance),
        );
    }
    rendered_areas
}

pub(in crate::tui) fn draw_project_trust_prompt(
    frame: &mut ratatui::Frame<'_>,
    cwd: &Path,
    options: &[ProjectTrustOption],
    selected: usize,
) {
    let root = frame.area();
    frame.render_widget(Clear, root);
    let area = inset(root, horizontal_gutter(root.width).saturating_add(1));
    let mut lines = vec![
        Line::from(Span::styled(
            "Trust project folder?",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            cwd.display().to_string(),
            Style::default().fg(Color::DarkGray),
        )),
        Line::default(),
        Line::from(
            "This allows pi to load .pi settings and resources, install missing project packages, and execute project extensions.",
        ),
        Line::default(),
    ];
    for (index, option) in options.iter().enumerate() {
        let is_selected = index == selected.min(options.len().saturating_sub(1));
        lines.push(Line::from(vec![
            Span::styled(
                if is_selected { "› " } else { "  " },
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                option.label.clone(),
                if is_selected {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::DarkGray)
                },
            ),
        ]));
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        "↑↓ select · enter confirm · esc do not trust",
        Style::default().fg(Color::DarkGray),
    )));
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
        return;
    }
    app.last_transcript_area.set(area);
    app.has_terminal_background.set(palette.has_background());
    let effective_appearance = app
        .theme_override
        .as_ref()
        .map_or(palette.terminal_appearance, |theme| theme.appearance);
    let palette =
        palette.with_effective_appearance(effective_appearance, app.theme_override.is_some());
    let active_theme = app.active_theme(effective_appearance);
    let layout = cached_transcript_layout(app, area.width, gutter, effective_appearance);
    let startup_height = layout.startup_height;
    let line_count = layout.line_count;
    let content_area = area;
    let viewport = usize::from(area.height);
    let max_scroll = line_count.saturating_sub(viewport);
    let from_bottom = app.scroll_from_bottom.min(max_scroll);
    let scroll = max_scroll.saturating_sub(from_bottom);
    let viewport_end = scroll.saturating_add(viewport);

    if startup_height > 0 {
        draw_startup_header(
            frame,
            area,
            app,
            gutter,
            palette,
            startup_height,
            scroll,
            viewport_end,
        );
    }

    for block in &layout.blocks {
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

        if let Some(text) = block.user_text.as_deref() {
            if let Some(background) = active_theme
                .bg_color(theme::BgToken::UserMessageBg)
                .or(palette.composer_background)
            {
                frame.render_widget(
                    Block::default().style(Style::default().bg(background)),
                    Rect::new(area.x, screen_y, area.width, visible_height),
                );
            }

            let content_start = block.start.saturating_add(1);
            let content_end = content_start.saturating_add(block.content_height);
            let content_visible_start = content_start.max(scroll);
            let content_visible_end = content_end.min(viewport_end);
            if content_visible_start < content_visible_end {
                let content_y = content_visible_start.saturating_sub(scroll);
                let content_screen_y = area
                    .y
                    .saturating_add(u16::try_from(content_y).unwrap_or(u16::MAX));
                let content_visible_height =
                    u16::try_from(content_visible_end.saturating_sub(content_visible_start))
                        .unwrap_or(u16::MAX)
                        .min(area.bottom().saturating_sub(content_screen_y));
                let content_scroll = content_visible_start.saturating_sub(content_start);
                draw_submitted_prompt(
                    frame,
                    Rect::new(area.x, content_screen_y, area.width, content_visible_height),
                    text,
                    content_scroll,
                    &active_theme,
                );
            }
        } else {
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
            let lines = if block.working {
                vec![working_status_line(
                    palette.terminal_appearance,
                    app.animation_frame,
                    app.working_elapsed_seconds(),
                )]
            } else if block.streaming {
                let mut lines = (*block.lines).clone();
                if let Some(indicator) = lines.first_mut().and_then(|line| line.spans.first_mut()) {
                    indicator.style = indicator.style.fg(activity_indicator_color(
                        palette.terminal_appearance,
                        app.animation_frame,
                    ));
                }
                lines
            } else {
                (*block.lines).clone()
            };
            frame.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: false })
                    .scroll((u16::try_from(content_scroll).unwrap_or(u16::MAX), 0)),
                Rect::new(content_area.x, screen_y, content_area.width, visible_height),
            );
            if let Some(index) = block.extension_index {
                app.extension_surface.record_transcript_graphics(
                    index,
                    Rect::new(content_area.x, screen_y, content_area.width, visible_height),
                    content_scroll,
                );
            }
        }
    }

    if line_count > viewport && area.width > 2 {
        let mut state = ScrollbarState::new(max_scroll.saturating_add(1))
            .position(scroll)
            .viewport_content_length(viewport);
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .thumb_symbol("▐")
                .thumb_style(active_theme.fg(theme::FgToken::ScrollbarThumb))
                .track_symbol(None)
                .begin_symbol(None)
                .end_symbol(None),
            area,
            &mut state,
        );
    }
}

pub(in crate::tui) fn draw_submitted_prompt(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    text: &str,
    scroll: usize,
    theme: &theme::Theme,
) {
    if area.is_empty() {
        return;
    }
    let text_style = theme.fg(theme::FgToken::UserMessageText);
    if scroll == 0 {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "› ",
                text_style.add_modifier(Modifier::BOLD),
            ))),
            Rect::new(area.x, area.y, area.width.min(2), 1),
        );
    }
    frame.render_widget(
        Paragraph::new(text.to_string())
            .style(text_style)
            .wrap(Wrap { trim: false })
            .scroll((u16::try_from(scroll).unwrap_or(u16::MAX), 0)),
        Rect::new(
            area.x.saturating_add(2),
            area.y,
            area.width.saturating_sub(3),
            area.height,
        ),
    );
}

#[allow(clippy::too_many_arguments)]
pub(in crate::tui) fn draw_startup_header(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    app: &App,
    gutter: u16,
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

    let height = u16::try_from(height).unwrap_or(u16::MAX);
    let scratch_area = Rect::new(0, 0, area.width, height);
    let mut scratch = Buffer::empty(scratch_area);
    render_startup_header(&mut scratch, inset(scratch_area, gutter), app, palette);

    for source_y in visible_start..visible_end {
        let target_y = area
            .y
            .saturating_add(u16::try_from(source_y.saturating_sub(scroll)).unwrap_or(u16::MAX));
        let source_y = u16::try_from(source_y).unwrap_or(u16::MAX);
        for x in 0..area.width {
            frame.buffer_mut()[(area.x.saturating_add(x), target_y)] =
                scratch[(x, source_y)].clone();
        }
    }
}

pub(in crate::tui) fn render_startup_header(
    buffer: &mut Buffer,
    area: Rect,
    app: &App,
    palette: UiPalette,
) {
    let width = area.width;
    if width < STARTUP_CARD_MIN_WIDTH {
        Widget::render(
            Paragraph::new(Line::from(vec![
                Span::styled(">_ ", Style::default().fg(Color::DarkGray)),
                Span::styled("pi", Style::default().add_modifier(Modifier::BOLD)),
            ])),
            area,
            buffer,
        );
        return;
    }
    let top_margin = STARTUP_CARD_TOP_MARGIN;
    let card_width = width.min(STARTUP_CARD_WIDTH);
    let height = startup_card_height(app, card_width).min(
        area.height
            .saturating_sub(top_margin)
            .saturating_sub(STARTUP_CARD_TRAILING_HEIGHT),
    );
    if height < 6 {
        return;
    }
    let card = Rect::new(
        area.x,
        area.y.saturating_add(top_margin),
        card_width,
        height,
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray));
    let inner_width = usize::from(card_width.saturating_sub(2));
    let text = startup_card_lines(app, palette.accent, inner_width);
    Widget::render(
        Paragraph::new(text).block(block).wrap(Wrap { trim: false }),
        card,
        buffer,
    );
    let tip_y = card.bottom().saturating_add(1);
    if tip_y < area.bottom() {
        Widget::render(
            Paragraph::new(Line::from(vec![
                Span::styled("Tip: ", Style::default().add_modifier(Modifier::BOLD)),
                Span::raw("type "),
                Span::styled("/", Style::default().fg(palette.accent)),
                Span::raw(" for commands or "),
                Span::styled("!", Style::default().fg(Color::Magenta)),
                Span::raw(" for shell"),
            ])),
            Rect::new(
                area.x.saturating_add(1),
                tip_y,
                area.width.saturating_sub(1),
                1,
            ),
            buffer,
        );
    }
}

fn startup_card_height(app: &App, card_width: u16) -> u16 {
    let inner_width = card_width.saturating_sub(2).max(1);
    let line_count = Paragraph::new(startup_card_lines(
        app,
        Color::Reset,
        usize::from(inner_width),
    ))
    .wrap(Wrap { trim: false })
    .line_count(inner_width)
    .max(1);
    u16::try_from(line_count)
        .unwrap_or(u16::MAX)
        .saturating_add(2)
}

fn startup_card_lines(app: &App, accent: Color, inner_width: usize) -> Vec<Line<'static>> {
    let directory = truncate_start(&compact_path(&app.cwd), inner_width.saturating_sub(12));
    let mut model = app.model.clone();
    if app.thinking != "off" {
        model.push(' ');
        model.push_str(&app.thinking);
    }
    let model = truncate_end(&model, inner_width.saturating_sub(30));
    vec![
        Line::from(vec![
            Span::raw(" "),
            Span::styled(">_ ", Style::default().fg(Color::DarkGray)),
            Span::styled("pi", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(
                format!(" (v{})", env!("CARGO_PKG_VERSION")),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        Line::default(),
        Line::from(vec![
            Span::styled(" model:      ", Style::default().fg(Color::DarkGray)),
            Span::raw(model),
            Span::raw("  "),
            Span::styled("/model", Style::default().fg(accent)),
            Span::styled(" to change", Style::default().fg(Color::DarkGray)),
        ]),
        Line::from(vec![
            Span::styled(" directory:  ", Style::default().fg(Color::DarkGray)),
            Span::raw(directory),
        ]),
        startup_inventory_line(JS_EXTENSIONS_LABEL, &app.registered_plugins.js_extensions),
        startup_inventory_line(RUST_PLUGINS_LABEL, &app.registered_plugins.rust_plugins),
    ]
}

fn startup_inventory_line(label: &'static str, registrations: &[String]) -> Line<'static> {
    Line::from(vec![
        Span::styled(label, Style::default().fg(Color::DarkGray)),
        Span::raw(if registrations.is_empty() {
            "none".to_string()
        } else {
            registrations.join(", ")
        }),
    ])
}

pub(in crate::tui) fn draw_context_panel(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    app: &App,
    suggestions: &[CommandSuggestion],
    palette: UiPalette,
) {
    let command_query = command_query(&app.input.text()).is_some();
    let model_query = model_query(&app.input.text()).is_some();
    let resume_query = resume_query(&app.input.text()).is_some();
    let lines = if suggestions.is_empty() && model_query {
        vec![Line::from(Span::styled(
            if app.model_specs.is_empty() {
                "  No registered models"
            } else {
                "  No matching models"
            },
            Style::default().fg(Color::DarkGray),
        ))]
    } else if suggestions.is_empty() && resume_query {
        vec![Line::from(Span::styled(
            if app.session_choices.is_empty() {
                "  No resumable sessions"
            } else {
                "  No matching sessions"
            },
            Style::default().fg(Color::DarkGray),
        ))]
    } else if suggestions.is_empty() && command_query {
        vec![Line::from(Span::styled(
            "  No matching commands",
            Style::default().fg(Color::DarkGray),
        ))]
    } else if suggestions.is_empty() {
        app.queue
            .steering
            .iter()
            .map(|text| {
                Line::from(vec![
                    Span::styled("  ↗  ", Style::default().fg(Color::DarkGray)),
                    Span::raw(text.clone()),
                    Span::styled("  steering", Style::default().fg(Color::DarkGray)),
                ])
            })
            .chain(app.queue.follow_up.iter().map(|text| {
                Line::from(vec![
                    Span::styled("  ↳  ", Style::default().fg(Color::DarkGray)),
                    Span::raw(text.clone()),
                    Span::styled("  queued", Style::default().fg(Color::DarkGray)),
                ])
            }))
            .take(5)
            .collect::<Vec<_>>()
    } else {
        draw_command_palette(
            frame,
            area,
            &mut app.command_palette.borrow_mut(),
            suggestions,
            palette,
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
    palette: UiPalette,
) {
    let resume_selector = suggestions
        .first()
        .is_some_and(|suggestion| suggestion.invocation.starts_with("/resume "));
    let skill_selector = suggestions
        .iter()
        .any(|suggestion| suggestion.invocation.starts_with("/skill:"));
    let area_width = usize::from(area.width);
    let label_width = if resume_selector {
        area_width.saturating_sub(34).clamp(20, 56)
    } else if skill_selector {
        suggestions
            .iter()
            .map(|suggestion| {
                UnicodeWidthStr::width(
                    suggestion
                        .label
                        .as_deref()
                        .unwrap_or(&suggestion.invocation),
                )
            })
            .max()
            .unwrap_or(20)
            .max(20)
            .min(area_width.saturating_sub(2))
    } else {
        20
    };
    let description_width = area_width.saturating_sub(label_width.saturating_add(2));
    selection.reconcile_len(suggestions.len());
    selection.set_highlight_style(
        Style::default()
            .fg(palette.accent)
            .add_modifier(Modifier::BOLD),
    );
    let selected_index = selection.selected().unwrap_or_default();
    let rows = suggestions
        .iter()
        .enumerate()
        .map(|(index, suggestion)| {
            let hint = suggestion
                .argument_hint
                .as_deref()
                .map_or_else(String::new, |hint| format!(" {hint}"));
            let selected = index == selected_index;
            let label_style = if selected {
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let description_style = if selected {
                label_style
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let label = suggestion
                .label
                .as_deref()
                .unwrap_or(&suggestion.invocation);
            let label = if suggestion.invocation.starts_with("/skill:") {
                label.to_string()
            } else {
                truncate_end(&format!("{label}{hint}"), label_width)
            };
            let label_padding = label_width.saturating_sub(UnicodeWidthStr::width(label.as_str()));
            Line::from(vec![
                Span::raw("  "),
                Span::styled(format!("{label}{}", " ".repeat(label_padding)), label_style),
                Span::styled(
                    truncate_end(&suggestion.description, description_width),
                    description_style,
                ),
            ])
        })
        .collect();
    selection.set_rows(rows);
    selection.view(frame, area);
}

pub(in crate::tui) fn draw_composer(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    app: &App,
    palette: UiPalette,
) {
    if area.is_empty() {
        return;
    }
    let active_theme = app.active_theme(palette.terminal_appearance);
    let input = app.input.text();
    let trimmed = input.trim_start();
    let is_bash_mode = trimmed.starts_with('!');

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
        active_theme.fg(theme::FgToken::Border)
    };

    // Render top horizontal border (with embedded working/compaction spinner when active)
    if area.height >= 2 {
        let top_line = build_editor_top_border(area.width, app, &active_theme, border_style);
        frame.render_widget(
            Paragraph::new(top_line),
            Rect::new(area.x, area.y, area.width, 1),
        );
    }
    // Render bottom horizontal border
    if area.height >= 3 {
        let bottom_line = Line::from(Span::styled(
            "─".repeat(usize::from(area.width)),
            border_style,
        ));
        frame.render_widget(
            Paragraph::new(bottom_line),
            Rect::new(area.x, area.bottom() - 1, area.width, 1),
        );
    }

    let marker_style = if is_bash_mode {
        active_theme
            .fg(theme::FgToken::BashMode)
            .add_modifier(Modifier::BOLD)
    } else if trimmed.starts_with('/') {
        active_theme
            .fg(theme::FgToken::Accent)
            .add_modifier(Modifier::BOLD)
    } else {
        active_theme
            .fg(theme::FgToken::Text)
            .add_modifier(Modifier::BOLD)
    };
    let content_y = area.y.saturating_add(u16::from(area.height > 1));
    let content_h = area
        .height
        .saturating_sub(u16::from(area.height >= 2) + u16::from(area.height >= 3))
        .max(1);
    let marker_area = Rect::new(area.x, content_y, area.width.min(COMPOSER_TEXT_OFFSET), 1);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled("› ", marker_style))),
        marker_area,
    );
    let inner = Rect::new(
        area.x.saturating_add(COMPOSER_TEXT_OFFSET),
        content_y,
        area.width
            .saturating_sub(COMPOSER_TEXT_OFFSET.saturating_add(1)),
        content_h,
    );
    frame.render_widget(app.input.widget(), inner);

    // Force-emit non-trailing composer cells so xterm.js / VS Code clears wide CJK trailing
    // halves cleanly when replaced by the 1-column REVERSED block cursor onColor::Reset bg.
    let buf = frame.buffer_mut();
    for y in inner.y..inner.bottom() {
        let mut skip_cols = 0usize;
        for x in inner.x..inner.right() {
            if skip_cols > 0 {
                skip_cols -= 1;
                continue;
            }
            let cell = &mut buf[(x, y)];
            let width = UnicodeWidthStr::width(cell.symbol()).max(1);
            cell.set_diff_option(ratatui::buffer::CellDiffOption::AlwaysUpdate);
            skip_cols = width.saturating_sub(1);
        }
    }
}

fn build_editor_top_border(
    width: u16,
    app: &App,
    theme: &theme::Theme,
    border_style: Style,
) -> Line<'static> {
    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let w = usize::from(width);
    if w == 0 {
        return Line::default();
    }
    let active_label = if app.compacting {
        Some("Compacting context...".to_string())
    } else if app.bash_line.is_some() {
        Some("Shell running... (esc to cancel)".to_string())
    } else if (app.is_running
        || app.awaiting_assistant
        || app.working_started_at.is_some()
        || app.status == "Working...")
        && !app.extension_surface.hide_working()
    {
        Some(format!(
            "Working... ({} • esc to interrupt)",
            format_elapsed_compact(app.working_elapsed_seconds())
        ))
    } else {
        None
    };

    let Some(label) = active_label else {
        return Line::from(Span::styled("─".repeat(w), border_style));
    };

    let spinner = SPINNER[app.animation_frame % SPINNER.len()];
    let badge_w = UnicodeWidthStr::width(spinner) + 1 + UnicodeWidthStr::width(label.as_str());
    if w >= badge_w + 5 {
        let trailing = w - badge_w - 4;
        Line::from(vec![
            Span::styled("── ", border_style),
            Span::styled(format!("{spinner} "), theme.fg(theme::FgToken::Accent)),
            Span::styled(label, theme.fg(theme::FgToken::Muted)),
            Span::styled(format!(" {}", "─".repeat(trailing)), border_style),
        ])
    } else {
        Line::from(Span::styled("─".repeat(w), border_style))
    }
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
    let area = inset(area, COMPOSER_TEXT_OFFSET);
    let active_theme = app.active_theme(palette.terminal_appearance);
    let tone = status_tone(app);
    let queued = app.queue.steering.len() + app.queue.follow_up.len();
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
        extension_statuses: &[],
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

pub(in crate::tui) fn input_cursor_position(input: &str, width: u16) -> (usize, usize) {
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

#[allow(clippy::too_many_arguments)]
pub(in crate::tui) fn render_rich_transcript_item(
    app: &App,
    index: usize,
    item: &TranscriptItem,
    width: u16,
    appearance: TerminalAppearance,
    markdown_appearance: crate::markdown::Appearance,
    theme: &theme::Theme,
    working_elapsed_seconds: u64,
) -> (Vec<Line<'static>>, Option<Color>) {
    let pad = usize::from(app.ui_settings.output_pad);
    let expand_hint = app.expand_key_hint();
    match item {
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
            let elapsed_ms = app
                .tool_started_at
                .get(id)
                .map(|started| started.elapsed().as_secs_f64() * 1_000.0);
            let card = tool_renderers::render_tool_card(tool_renderers::ToolRenderInput {
                name,
                args: &parsed_args,
                fallback_detail: detail.as_deref(),
                fallback_output: output.as_deref(),
                render_result: render_result.as_ref(),
                edit_preview: app
                    .tool_edit_previews
                    .get(id)
                    .and_then(|entry| entry.preview.as_ref()),
                state,
                expanded: app.item_expanded(index),
                expand_key_hint: &expand_hint,
                cwd: &app.cwd,
                output_pad: pad,
                max_width: Some(width),
                elapsed_ms,
                theme,
            });
            (card.lines, card.background)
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
                theme,
            );
            (card.lines, card.background)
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
            markdown_appearance,
            theme,
        ),
        TranscriptItem::BranchSummary { summary } => render_custom_box_card(
            "[branch]",
            "Branch summary",
            Some(&format!("**Branch Summary**\n\n{summary}")),
            app.item_expanded(index),
            &expand_hint,
            pad,
            markdown_appearance,
            theme,
        ),
        TranscriptItem::SkillInvocation { name, content } => render_skill_box_card(
            name,
            content,
            app.item_expanded(index),
            &expand_hint,
            pad,
            markdown_appearance,
            theme,
        ),
        TranscriptItem::Custom {
            entry,
            fallback,
            message: true,
        } => {
            let custom_type = entry
                .get("customType")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("custom");
            let body = fallback
                .strip_prefix(&format!("[{custom_type}]\n"))
                .unwrap_or(fallback);
            render_always_open_custom_card(
                &format!("[{custom_type}]"),
                body,
                pad,
                markdown_appearance,
                theme,
            )
        }
        TranscriptItem::Assistant {
            text,
            thinking,
            streaming,
            error,
        } => {
            let lines = render_assistant_with_thinking(
                text,
                thinking,
                *streaming,
                error.as_deref(),
                app.thinking_hidden(index),
                appearance,
                markdown_appearance,
                theme,
                app.animation_frame,
                working_elapsed_seconds,
            );
            (lines, None)
        }
        _ => (
            transcript_item_lines(
                item,
                appearance,
                app.animation_frame,
                app.tools_expanded,
                working_elapsed_seconds,
            ),
            None,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn render_assistant_with_thinking(
    text: &str,
    thinking: &str,
    streaming: bool,
    error: Option<&str>,
    hide_thinking: bool,
    appearance: TerminalAppearance,
    markdown_appearance: crate::markdown::Appearance,
    theme: &theme::Theme,
    animation_frame: usize,
    working_elapsed_seconds: u64,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let trimmed_thinking = thinking.trim();
    if !trimmed_thinking.is_empty() {
        let thinking_style = theme
            .fg(theme::FgToken::ThinkingText)
            .add_modifier(Modifier::ITALIC);
        if hide_thinking {
            lines.push(Line::from(Span::styled("Thinking...", thinking_style)));
        } else {
            let mut md_lines = crate::markdown::render(
                trimmed_thinking,
                streaming,
                markdown_theme_for(markdown_appearance),
            )
            .lines;
            for line in &mut md_lines {
                for span in &mut line.spans {
                    span.style = thinking_style;
                }
            }
            lines.extend(md_lines);
        }
    }

    if !text.trim().is_empty() || (trimmed_thinking.is_empty() && streaming) {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.extend(render_assistant_markdown_with_appearance(
            text,
            streaming,
            appearance,
            markdown_appearance,
            animation_frame,
            working_elapsed_seconds,
        ));
    }

    if let Some(err) = error {
        if lines.is_empty() {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{STATUS_DOT} "),
                    theme.fg(theme::FgToken::Error).add_modifier(Modifier::BOLD),
                ),
                Span::styled(err.to_string(), theme.fg(theme::FgToken::Error)),
            ]));
        } else {
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                format!("  {err}"),
                theme.fg(theme::FgToken::Error),
            )));
        }
    }
    lines
}

#[allow(clippy::too_many_arguments)]
fn render_custom_box_card(
    badge: &str,
    collapsed_summary: &str,
    expanded_markdown: Option<&str>,
    expanded: bool,
    expand_hint: &str,
    pad: usize,
    markdown_appearance: crate::markdown::Appearance,
    theme: &theme::Theme,
) -> (Vec<Line<'static>>, Option<Color>) {
    let pad_str = " ".repeat(pad);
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
    if expanded && let Some(md) = expanded_markdown {
        for md_line in
            crate::markdown::render(md, false, markdown_theme_for(markdown_appearance)).lines
        {
            let mut spans = vec![Span::raw(pad_str.clone())];
            spans.extend(md_line.spans);
            lines.push(Line::from(spans));
        }
    } else {
        lines.push(Line::from(vec![
            Span::raw(pad_str),
            Span::styled(
                format!("{collapsed_summary} ("),
                theme.fg(theme::FgToken::CustomMessageText),
            ),
            Span::styled(expand_hint.to_string(), theme.fg(theme::FgToken::Dim)),
            Span::styled(" to expand)", theme.fg(theme::FgToken::CustomMessageText)),
        ]));
    }
    lines.push(Line::default());
    (lines, theme.bg_color(theme::BgToken::CustomMessageBg))
}

fn render_skill_box_card(
    name: &str,
    content: &str,
    expanded: bool,
    expand_hint: &str,
    pad: usize,
    markdown_appearance: crate::markdown::Appearance,
    theme: &theme::Theme,
) -> (Vec<Line<'static>>, Option<Color>) {
    let pad_str = " ".repeat(pad);
    let mut lines = vec![Line::default()];
    if expanded {
        lines.push(Line::from(vec![
            Span::raw(pad_str.clone()),
            Span::styled(
                "[skill]",
                theme
                    .fg(theme::FgToken::CustomMessageLabel)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
        let md = format!("**{name}**\n\n{content}");
        for md_line in
            crate::markdown::render(&md, false, markdown_theme_for(markdown_appearance)).lines
        {
            let mut spans = vec![Span::raw(pad_str.clone())];
            spans.extend(md_line.spans);
            lines.push(Line::from(spans));
        }
    } else {
        lines.push(Line::from(vec![
            Span::raw(pad_str),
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
        ]));
    }
    lines.push(Line::default());
    (lines, theme.bg_color(theme::BgToken::CustomMessageBg))
}

fn render_always_open_custom_card(
    badge: &str,
    body: &str,
    pad: usize,
    markdown_appearance: crate::markdown::Appearance,
    theme: &theme::Theme,
) -> (Vec<Line<'static>>, Option<Color>) {
    let pad_str = " ".repeat(pad);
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
    ];
    if !body.trim().is_empty() {
        lines.push(Line::default());
        for md_line in
            crate::markdown::render(body, false, markdown_theme_for(markdown_appearance)).lines
        {
            let mut spans = vec![Span::raw(pad_str.clone())];
            spans.extend(md_line.spans);
            lines.push(Line::from(spans));
        }
    }
    lines.push(Line::default());
    (lines, theme.bg_color(theme::BgToken::CustomMessageBg))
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

pub(in crate::tui) fn transcript_item_lines(
    item: &TranscriptItem,
    terminal_appearance: TerminalAppearance,
    animation_frame: usize,
    tools_expanded: bool,
    working_elapsed_seconds: u64,
) -> Vec<Line<'static>> {
    let theme = theme::Theme::system(terminal_appearance);
    let mut lines = Vec::new();
    match item {
        TranscriptItem::User(text) => {
            let first_line = lines.len();
            push_plain_text(&mut lines, text, "    ");
            if let Some(line) = lines.get_mut(first_line) {
                line.spans[0] = Span::styled("  › ", Style::default().add_modifier(Modifier::BOLD));
            } else {
                lines.push(Line::from(Span::styled(
                    "  ›",
                    Style::default().add_modifier(Modifier::BOLD),
                )));
            }
        }
        TranscriptItem::Notice(text) | TranscriptItem::Custom { fallback: text, .. } => {
            push_plain_text(&mut lines, text, "  ");
            for line in &mut lines {
                for span in &mut line.spans {
                    span.style = Style::default().fg(Color::DarkGray);
                }
            }
        }
        TranscriptItem::Assistant {
            text,
            thinking,
            streaming,
            error,
        } => {
            let md_appearance = markdown_theme(terminal_appearance).appearance();
            lines.extend(render_assistant_with_thinking(
                text,
                thinking,
                *streaming,
                error.as_deref(),
                false,
                terminal_appearance,
                md_appearance,
                &theme,
                animation_frame,
                working_elapsed_seconds,
            ));
        }
        TranscriptItem::Tool {
            name,
            detail,
            input,
            output,
            render_result,
            state,
            ..
        } => {
            let parsed_args = input
                .as_deref()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            let card = tool_renderers::render_tool_card(tool_renderers::ToolRenderInput {
                name,
                args: &parsed_args,
                fallback_detail: detail.as_deref(),
                fallback_output: output.as_deref(),
                render_result: render_result.as_ref(),
                edit_preview: None,
                state,
                expanded: tools_expanded,
                expand_key_hint: "ctrl+o",
                cwd: ".",
                output_pad: 1,
                max_width: None,
                elapsed_ms: None,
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
                &theme,
            );
            lines.extend(card.lines);
        }
        TranscriptItem::CompactionSummary {
            tokens_before,
            summary,
        } => {
            let (card_lines, _) = render_custom_box_card(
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
                markdown_theme(terminal_appearance).appearance(),
                &theme,
            );
            lines.extend(card_lines);
        }
        TranscriptItem::BranchSummary { summary } => {
            let (card_lines, _) = render_custom_box_card(
                "[branch]",
                "Branch summary",
                Some(&format!("**Branch Summary**\n\n{summary}")),
                tools_expanded,
                "ctrl+o",
                1,
                markdown_theme(terminal_appearance).appearance(),
                &theme,
            );
            lines.extend(card_lines);
        }
        TranscriptItem::SkillInvocation { name, content } => {
            let (card_lines, _) = render_skill_box_card(
                name,
                content,
                tools_expanded,
                "ctrl+o",
                1,
                markdown_theme(terminal_appearance).appearance(),
                &theme,
            );
            lines.extend(card_lines);
        }
    }
    lines
}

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
    let mut lines =
        render_assistant_markdown_at(text, streaming, terminal_appearance, animation_frame, 0);
    if text.is_empty()
        && streaming
        && let Some(indicator) = lines.first_mut().and_then(|line| line.spans.first_mut())
    {
        indicator.style = indicator.style.fg(activity_indicator_color(
            terminal_appearance,
            animation_frame,
        ));
    }
    lines
}

#[cfg(test)]
pub(in crate::tui) fn render_assistant_markdown_at(
    text: &str,
    streaming: bool,
    terminal_appearance: TerminalAppearance,
    animation_frame: usize,
    working_elapsed_seconds: u64,
) -> Vec<Line<'static>> {
    render_assistant_markdown_with_appearance(
        text,
        streaming,
        terminal_appearance,
        markdown_theme(terminal_appearance).appearance(),
        animation_frame,
        working_elapsed_seconds,
    )
}

pub(in crate::tui) fn render_assistant_markdown_with_appearance(
    text: &str,
    streaming: bool,
    terminal_appearance: TerminalAppearance,
    markdown_appearance: crate::markdown::Appearance,
    animation_frame: usize,
    working_elapsed_seconds: u64,
) -> Vec<Line<'static>> {
    let mut lines =
        crate::markdown::render(text, streaming, markdown_theme_for(markdown_appearance)).lines;
    while lines.first().is_some_and(markdown_line_is_blank) {
        lines.remove(0);
    }
    while lines.last().is_some_and(markdown_line_is_blank) {
        lines.pop();
    }
    if lines.is_empty() && streaming {
        return vec![working_status_line(
            terminal_appearance,
            animation_frame,
            working_elapsed_seconds,
        )];
    }
    if let Some(first) = lines.first_mut() {
        let dot_style = if streaming {
            Style::default()
                .fg(activity_indicator_color(
                    terminal_appearance,
                    animation_frame,
                ))
                .add_modifier(Modifier::BOLD)
        } else if markdown_appearance == crate::markdown::Appearance::Ansi {
            Style::default()
                .add_modifier(Modifier::DIM)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD)
        };
        first
            .spans
            .insert(0, Span::styled(format!("{STATUS_DOT} "), dot_style));
    }
    lines
}

pub(in crate::tui) fn working_status_line(
    appearance: TerminalAppearance,
    animation_frame: usize,
    elapsed_seconds: u64,
) -> Line<'static> {
    let leading_color = working_shimmer_color(appearance, animation_frame, 0);
    let mut spans = vec![Span::styled(
        format!("{STATUS_DOT} "),
        Style::default()
            .fg(leading_color)
            .add_modifier(Modifier::BOLD),
    )];
    for (index, character) in "Working...".chars().enumerate() {
        spans.push(Span::styled(
            character.to_string(),
            Style::default()
                .fg(working_shimmer_color(appearance, animation_frame, index))
                .add_modifier(Modifier::BOLD),
        ));
    }
    let muted = Style::default().fg(Color::DarkGray);
    spans.extend([
        Span::styled(
            format!(" ({} • ", format_elapsed_compact(elapsed_seconds)),
            muted,
        ),
        Span::styled("esc", muted.add_modifier(Modifier::BOLD)),
        Span::styled(" to interrupt)", muted),
    ]);
    Line::from(spans)
}

pub(in crate::tui) fn working_shimmer_color(
    appearance: TerminalAppearance,
    animation_frame: usize,
    character_index: usize,
) -> Color {
    let phase = animation_frame % 11;
    let distance = phase.abs_diff(character_index);
    match (appearance, distance) {
        (TerminalAppearance::Light, 0) => Color::Rgb(45, 45, 48),
        (TerminalAppearance::Light, 1) => Color::Rgb(90, 90, 94),
        (TerminalAppearance::Light, 2) => Color::Rgb(132, 132, 137),
        (TerminalAppearance::Light, _) => Color::Rgb(174, 174, 178),
        (TerminalAppearance::Dark, 0) => Color::Rgb(245, 245, 247),
        (TerminalAppearance::Dark, 1) => Color::Rgb(209, 209, 214),
        (TerminalAppearance::Dark, 2) => Color::Rgb(162, 162, 167),
        (TerminalAppearance::Dark, _) => Color::Rgb(99, 99, 102),
    }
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

pub(in crate::tui) fn activity_indicator_color(
    appearance: TerminalAppearance,
    animation_frame: usize,
) -> Color {
    let colors = match appearance {
        TerminalAppearance::Light => [
            Color::Rgb(138, 109, 0),
            Color::Rgb(181, 137, 0),
            Color::Rgb(210, 153, 34),
            Color::Rgb(181, 137, 0),
        ],
        TerminalAppearance::Dark => [
            Color::Rgb(110, 93, 22),
            Color::Rgb(198, 144, 38),
            Color::Rgb(242, 204, 96),
            Color::Rgb(198, 144, 38),
        ],
    };
    colors[animation_frame % colors.len()]
}

pub(in crate::tui) fn markdown_line_is_blank(line: &Line<'_>) -> bool {
    line.style.bg.is_none()
        && line
            .spans
            .iter()
            .all(|span| span.content.trim().is_empty() && span.style.bg.is_none())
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
    let ui = &app.extension_surface;
    let editor = ui.height(P::Editor, root.height.saturating_sub(2));
    let header = ui.height(P::Header, root.height / 3);
    let above = ui.height(P::AboveEditor, root.height / 3);
    let below = ui.height(P::BelowEditor, root.height / 3);
    let footer = ui.height(P::Footer, root.height / 3).max(1);
    let composer = if editor > 0 {
        editor.max(3)
    } else {
        let content_width = root
            .width
            .saturating_sub(COMPOSER_TEXT_OFFSET.saturating_add(1))
            .max(1);
        let (cursor_row, _) = input_cursor_position(&app.input.text(), content_width);
        u16::try_from(cursor_row.saturating_add(1).clamp(1, 5))
            .unwrap_or(5)
            .saturating_add(2)
    };
    let suggestions = suggestions_for_app(app);
    let context = if editor == 0 {
        suggestions
            .len()
            .max(app.queue.steering.len() + app.queue.follow_up.len())
            .min(5) as u16
    } else {
        0
    };
    let transcript = desired_transcript_height(app, root.width, horizontal_gutter(root.width)).min(
        root.height
            .saturating_sub(header + above + below + footer + composer + context),
    );
    let areas = Layout::vertical([
        Constraint::Length(header),
        Constraint::Length(transcript),
        Constraint::Length(above),
        Constraint::Length(context),
        Constraint::Length(composer),
        Constraint::Length(below),
        Constraint::Length(footer),
        Constraint::Min(0),
    ])
    .split(root);
    UiAreas {
        header: areas[0],
        transcript: areas[1],
        above_editor: areas[2],
        context: areas[3],
        composer: areas[4],
        below_editor: areas[5],
        footer: areas[6],
        gutter: horizontal_gutter(root.width),
    }
}
fn draw_extension_layout(frame: &mut ratatui::Frame<'_>, app: &App, palette: UiPalette) -> UiAreas {
    use pi_plugin::UiRegionPlacement as P;
    let areas = extension_areas(frame.area(), app);
    let ui = &app.extension_surface;
    ui.draw_regions(frame, P::Header, areas.header);
    draw_transcript(frame, areas.transcript, app, areas.gutter, palette);
    ui.draw_regions(frame, P::AboveEditor, areas.above_editor);
    draw_context_panel(
        frame,
        areas.context,
        app,
        &suggestions_for_app(app),
        palette,
    );
    if ui.height(P::Editor, frame.area().height) > 0 {
        ui.draw_regions(frame, P::Editor, areas.composer);
    } else {
        draw_composer(frame, areas.composer, app, palette);
    }
    ui.draw_regions(frame, P::BelowEditor, areas.below_editor);
    if ui.height(P::Footer, frame.area().height) > 0 {
        ui.draw_regions(frame, P::Footer, areas.footer);
    } else {
        draw_footer(frame, areas.footer, app, palette);
    }
    ui.draw_overlays(frame);
    areas
}
