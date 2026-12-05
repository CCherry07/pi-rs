//! Interactive fullscreen transcript scrollbar geometry, rendering, and pointer scrubbing.
//!
//! Ported from `legacy/pi/packages/tui/src/layout.ts` (`getScrollbarGeometry`/`paintScrollbar`)
//! and `legacy/pi/packages/tui/src/components/scroll-view.ts`.

use std::time::{Duration, Instant};

use pi_settings::FullscreenScrollbarSetting;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;

pub(in crate::tui) const SCROLLBAR_AUTO_HIDE_DELAY: Duration = Duration::from_millis(1000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) struct ScrollbarGeometry {
    pub(in crate::tui) column: u16,
    pub(in crate::tui) track_top: u16,
    pub(in crate::tui) track_height: u16,
    pub(in crate::tui) thumb_top: u16,
    pub(in crate::tui) thumb_height: u16,
    pub(in crate::tui) max_scroll_top: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::tui) struct ScrollbarInteraction {
    pub(in crate::tui) hovered: bool,
    pub(in crate::tui) drag_grab_offset: Option<u16>,
    pub(in crate::tui) transient_visible_until: Option<Instant>,
}

impl ScrollbarInteraction {
    pub(in crate::tui) fn is_active(&self) -> bool {
        self.hovered || self.drag_grab_offset.is_some()
    }

    pub(in crate::tui) fn mark_activity(&mut self, now: Instant) {
        self.transient_visible_until = Some(now + SCROLLBAR_AUTO_HIDE_DELAY);
    }

    pub(in crate::tui) fn is_visible(
        &self,
        mode: FullscreenScrollbarSetting,
        content_height: usize,
        viewport_height: usize,
        now: Instant,
    ) -> bool {
        if viewport_height == 0 {
            return false;
        }
        match mode {
            FullscreenScrollbarSetting::Hidden => false,
            FullscreenScrollbarSetting::Always => true,
            FullscreenScrollbarSetting::Auto => {
                content_height > viewport_height
                    && (self.is_active()
                        || self
                            .transient_visible_until
                            .is_some_and(|until| now < until))
            }
        }
    }

    pub(in crate::tui) fn expire(&mut self, now: Instant) -> bool {
        if !self.is_active()
            && self
                .transient_visible_until
                .is_some_and(|until| now >= until)
        {
            self.transient_visible_until = None;
            return true;
        }
        false
    }
}

/// Content width available to transcript lines after reserving 1 column in `always` mode.
pub(in crate::tui) fn transcript_content_width(
    area_width: u16,
    mode: FullscreenScrollbarSetting,
) -> u16 {
    if mode == FullscreenScrollbarSetting::Always && area_width > 1 {
        area_width - 1
    } else {
        area_width
    }
}

/// Computes scrollbar track/thumb geometry matching `legacy/pi/packages/tui/src/layout.ts`.
pub(in crate::tui) fn scrollbar_geometry(
    area: Rect,
    content_height: usize,
    scroll_top: usize,
    mode: FullscreenScrollbarSetting,
    interaction: &ScrollbarInteraction,
    include_hidden_auto: bool,
    now: Instant,
) -> Option<ScrollbarGeometry> {
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let track_height = usize::from(area.height);
    let can_reveal_hidden_auto = include_hidden_auto
        && mode == FullscreenScrollbarSetting::Auto
        && content_height > track_height;
    if !interaction.is_visible(mode, content_height, track_height, now) && !can_reveal_hidden_auto {
        return None;
    }
    let min_thumb_height = track_height.min(2);
    let thumb_height = if content_height == 0 {
        track_height
    } else {
        let proportional = ((track_height * track_height) as f64 / content_height as f64).round();
        (proportional as usize).clamp(min_thumb_height, track_height)
    };
    let max_scroll_top = content_height.saturating_sub(track_height);
    let max_thumb_top = track_height.saturating_sub(thumb_height);
    let thumb_offset = if max_scroll_top == 0 {
        0
    } else {
        ((scroll_top.min(max_scroll_top) as f64 / max_scroll_top as f64) * max_thumb_top as f64)
            .round() as usize
    };
    let column = area.x.saturating_add(area.width.saturating_sub(1));
    Some(ScrollbarGeometry {
        column,
        track_top: area.y,
        track_height: area.height,
        thumb_top: area
            .y
            .saturating_add(u16::try_from(thumb_offset).unwrap_or(u16::MAX)),
        thumb_height: u16::try_from(thumb_height).unwrap_or(area.height),
        max_scroll_top,
    })
}

/// Converts a vertical mouse row into a target `scroll_top` given the drag grab offset.
pub(in crate::tui) fn scroll_top_for_pointer(
    geometry: ScrollbarGeometry,
    pointer_y: u16,
    grab_offset: u16,
) -> usize {
    let max_thumb_offset = geometry.track_height.saturating_sub(geometry.thumb_height);
    if max_thumb_offset == 0 || geometry.max_scroll_top == 0 {
        return 0;
    }
    let relative = pointer_y
        .saturating_sub(geometry.track_top)
        .saturating_sub(grab_offset)
        .min(max_thumb_offset);
    ((f64::from(relative) / f64::from(max_thumb_offset)) * geometry.max_scroll_top as f64).round()
        as usize
}

/// Paints the 1-column scrollbar onto `buffer` with `│` track and `┃`/`█` thumb glyphs.
pub(in crate::tui) fn paint_scrollbar(
    buffer: &mut Buffer,
    geometry: ScrollbarGeometry,
    active: bool,
    track_style: Style,
    thumb_style: Style,
    preserve_target_bg: bool,
) {
    let thumb_glyph = if active { "█" } else { "┃" };
    let thumb_end = geometry.thumb_top.saturating_add(geometry.thumb_height);
    for offset in 0..geometry.track_height {
        let row = geometry.track_top.saturating_add(offset);
        let Some(cell) = buffer.cell_mut((geometry.column, row)) else {
            continue;
        };
        let is_thumb = row >= geometry.thumb_top && row < thumb_end;
        let existing_bg = cell.bg;
        let mut style = if is_thumb { thumb_style } else { track_style };
        if preserve_target_bg {
            style = style.bg(existing_bg);
        }
        cell.set_symbol(if is_thumb { thumb_glyph } else { "│" });
        cell.set_style(style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    #[test]
    fn scrollbar_geometry_and_pointer_scrub_match_legacy_pi() {
        let now = Instant::now();
        let area = Rect::new(0, 0, 40, 10);
        let mut interaction = ScrollbarInteraction::default();
        assert!(
            scrollbar_geometry(
                area,
                50,
                40,
                FullscreenScrollbarSetting::Auto,
                &interaction,
                false,
                now
            )
            .is_none()
        );

        interaction.mark_activity(now);
        let geom = scrollbar_geometry(
            area,
            50,
            40,
            FullscreenScrollbarSetting::Auto,
            &interaction,
            false,
            now,
        )
        .expect("visible after activity");
        assert_eq!(geom.column, 39);
        assert_eq!(geom.thumb_height, 2);
        assert_eq!(geom.thumb_top, 8);
        assert_eq!(scroll_top_for_pointer(geom, 0, 0), 0);
        assert_eq!(scroll_top_for_pointer(geom, 8, 0), 40);

        let mut buf = Buffer::empty(area);
        paint_scrollbar(
            &mut buf,
            geom,
            false,
            Style::default().fg(Color::DarkGray),
            Style::default().fg(Color::Gray),
            true,
        );
        assert_eq!(buf[(39, 0)].symbol(), "│");
        assert_eq!(buf[(39, 8)].symbol(), "┃");
        assert_eq!(buf[(39, 9)].symbol(), "┃");

        paint_scrollbar(
            &mut buf,
            geom,
            true,
            Style::default().fg(Color::DarkGray),
            Style::default().fg(Color::Gray),
            true,
        );
        assert_eq!(buf[(39, 8)].symbol(), "█");
    }
}
