//! In-transcript search (`Ctrl+Shift+F`), matching `legacy/pi/packages/tui/src/alt-screen-search.ts`.
//!
//! Renders a floating 3-row search box in the top-right of the transcript viewport, highlights
//! every visible match with `SearchMatchBg`/`SearchMatchText`, and lets the user step forward
//! (`Enter`) or backward (`Shift+Enter`) or click the bottom-border navigation buttons.

use std::cell::Cell;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::theme::{BgToken, FgToken, Theme};
use super::transcript::truncate_end;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::tui) struct SearchSegment {
    pub(in crate::tui) row: usize,
    pub(in crate::tui) start_col: usize,
    pub(in crate::tui) end_col: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::tui) struct SearchMatch {
    pub(in crate::tui) segments: Vec<SearchSegment>,
}

impl SearchMatch {
    pub(in crate::tui) fn first_row(&self) -> usize {
        self.segments.first().map_or(0, |seg| seg.row)
    }
}

#[derive(Clone, Debug, Default)]
pub(in crate::tui) struct TranscriptSearchState {
    pub(in crate::tui) active: bool,
    pub(in crate::tui) query: String,
    pub(in crate::tui) matches: Vec<SearchMatch>,
    pub(in crate::tui) active_index: usize,
    pub(in crate::tui) box_rect: Cell<Option<Rect>>,
    pub(in crate::tui) prev_btn_cols: Cell<Option<(u16, u16)>>,
    pub(in crate::tui) next_btn_cols: Cell<Option<(u16, u16)>>,
    pub(in crate::tui) hovered_dir: Cell<Option<i8>>,
}

impl TranscriptSearchState {
    pub(in crate::tui) fn open(&mut self) {
        self.active = true;
    }

    pub(in crate::tui) fn close(&mut self) {
        self.active = false;
        self.matches.clear();
        self.active_index = 0;
        self.box_rect.set(None);
        self.prev_btn_cols.set(None);
        self.next_btn_cols.set(None);
        self.hovered_dir.set(None);
    }

    #[cfg(test)]
    pub(in crate::tui) fn reindex(&mut self, lines: &[Line<'_>]) {
        self.matches = find_transcript_matches(lines, &self.query);
        self.clamp_active_index();
    }

    pub(in crate::tui) fn reindex_blocks(
        &mut self,
        blocks: &[super::layout_cache::CachedTranscriptBlock],
    ) {
        self.matches = find_transcript_matches_in_blocks(blocks, &self.query);
        self.clamp_active_index();
    }

    fn clamp_active_index(&mut self) {
        if self.matches.is_empty() {
            self.active_index = 0;
        } else if self.active_index >= self.matches.len() {
            self.active_index = self.matches.len() - 1;
        }
    }

    pub(in crate::tui) fn step(&mut self, direction: i8) -> Option<usize> {
        if self.matches.is_empty() {
            return None;
        }
        let len = self.matches.len();
        self.active_index = if direction < 0 {
            if self.active_index == 0 {
                len - 1
            } else {
                self.active_index - 1
            }
        } else {
            (self.active_index + 1) % len
        };
        Some(self.matches[self.active_index].first_row())
    }

    pub(in crate::tui) fn active_row(&self) -> Option<usize> {
        self.matches
            .get(self.active_index)
            .map(SearchMatch::first_row)
    }

    /// Hit-test mouse column/row against the search box bottom-border `↑` / `↓` buttons.
    pub(in crate::tui) fn nav_direction_at(&self, col: u16, row: u16) -> Option<i8> {
        let rect = self.box_rect.get()?;
        if row != rect.bottom().saturating_sub(1) {
            return None;
        }
        if let Some((start, end)) = self.prev_btn_cols.get()
            && col >= start
            && col < end
        {
            return Some(-1);
        }
        if let Some((start, end)) = self.next_btn_cols.get()
            && col >= start
            && col < end
        {
            return Some(1);
        }
        None
    }
}

struct SourceSpan {
    text_start: usize,
    text_end: usize,
    row: usize,
    start_col: usize,
    end_col: usize,
}

fn normalize_query(query: &str) -> String {
    query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Build a whitespace-normalized corpus across rendered transcript lines and return all
/// case-insensitive matches mapped back to `(row, start_col, end_col)` cell segments.
#[cfg(test)]
pub(in crate::tui) fn find_transcript_matches(lines: &[Line<'_>], query: &str) -> Vec<SearchMatch> {
    find_transcript_matches_iter(lines.iter().enumerate(), query)
}

/// Zero-clone search directly over cached transcript blocks (avoids cloning every `Line` in the
/// transcript into a flat `Vec` on each search keystroke).
pub(in crate::tui) fn find_transcript_matches_in_blocks(
    blocks: &[super::layout_cache::CachedTranscriptBlock],
    query: &str,
) -> Vec<SearchMatch> {
    let iter = blocks.iter().flat_map(|block| {
        block
            .lines
            .iter()
            .enumerate()
            .map(move |(offset, line)| (block.start + offset, line))
    });
    find_transcript_matches_iter(iter, query)
}

fn find_transcript_matches_iter<'a>(
    rows: impl Iterator<Item = (usize, &'a Line<'a>)>,
    query: &str,
) -> Vec<SearchMatch> {
    let needle = normalize_query(query);
    if needle.is_empty() {
        return Vec::new();
    }

    let mut corpus = String::new();
    let mut spans: Vec<SourceSpan> = Vec::new();
    let mut pending_sep = false;

    for (row, line) in rows {
        let mut col = 0usize;
        for span in &line.spans {
            for ch in span.content.chars() {
                let ch_width = if ch.is_ascii() {
                    1usize
                } else {
                    UnicodeWidthChar::width(ch).unwrap_or(0)
                };
                if ch.is_whitespace() {
                    if !corpus.is_empty() {
                        pending_sep = true;
                    }
                    col += ch_width.max(1);
                    continue;
                }
                if pending_sep {
                    corpus.push(' ');
                    pending_sep = false;
                }
                let text_start = corpus.len();
                if ch.is_ascii() {
                    corpus.push(ch.to_ascii_lowercase());
                } else {
                    for lc in ch.to_lowercase() {
                        corpus.push(lc);
                    }
                }
                let text_end = corpus.len();
                spans.push(SourceSpan {
                    text_start,
                    text_end,
                    row,
                    start_col: col,
                    end_col: col + ch_width.max(1),
                });
                col += ch_width;
            }
        }
        if !corpus.is_empty() {
            pending_sep = true;
        }
    }

    if corpus.is_empty() || spans.is_empty() {
        return Vec::new();
    }

    let mut matches = Vec::new();
    let mut search_from = 0usize;
    let mut span_idx = 0usize;
    while let Some(rel) = corpus[search_from..].find(&needle) {
        let start = search_from + rel;
        let end = start + needle.len();
        while span_idx < spans.len() && spans[span_idx].text_end <= start {
            span_idx += 1;
        }
        let mut segments: Vec<SearchSegment> = Vec::new();
        for span in &spans[span_idx..] {
            if span.text_start >= end {
                break;
            }
            if span.text_end <= start {
                continue;
            }
            if let Some(last) = segments.last_mut()
                && last.row == span.row
                && span.start_col <= last.end_col
            {
                last.end_col = last.end_col.max(span.end_col);
            } else {
                segments.push(SearchSegment {
                    row: span.row,
                    start_col: span.start_col,
                    end_col: span.end_col,
                });
            }
        }
        if !segments.is_empty() {
            matches.push(SearchMatch { segments });
        }
        search_from = end;
    }

    matches
}

/// Highlight all visible search match segments directly in the rendered transcript buffer.
pub(in crate::tui) fn paint_search_highlights(
    buffer: &mut Buffer,
    transcript_area: Rect,
    content_width: u16,
    scroll_offset: usize,
    search: &TranscriptSearchState,
    theme: &Theme,
) {
    if !search.active || search.matches.is_empty() || transcript_area.is_empty() {
        return;
    }
    let visible_end = scroll_offset.saturating_add(usize::from(transcript_area.height));
    let base_highlight = theme
        .fg(FgToken::SearchMatchText)
        .patch(theme.bg(BgToken::SearchMatchBg))
        .add_modifier(Modifier::UNDERLINED);
    let active_highlight = theme
        .fg(FgToken::SearchMatchText)
        .patch(theme.bg(BgToken::SearchMatchBg))
        .add_modifier(Modifier::BOLD | Modifier::REVERSED);

    for (idx, m) in search.matches.iter().enumerate() {
        let style = if idx == search.active_index {
            active_highlight
        } else {
            base_highlight
        };
        for seg in &m.segments {
            if seg.row < scroll_offset || seg.row >= visible_end {
                continue;
            }
            let screen_y = transcript_area
                .y
                .saturating_add((seg.row - scroll_offset) as u16);
            let max_col = usize::from(content_width);
            let col_start = seg.start_col.min(max_col);
            let col_end = seg.end_col.min(max_col);
            for col in col_start..col_end {
                let screen_x = transcript_area.x.saturating_add(col as u16);
                if screen_x < transcript_area.right() && screen_y < transcript_area.bottom() {
                    buffer[(screen_x, screen_y)].set_style(style);
                }
            }
        }
    }
}

/// Render the floating top-right 3-row search overlay box inside `transcript_area`,
/// matching `legacy/pi/packages/tui/src/alt-screen-search.ts`.
pub(in crate::tui) fn draw_search_overlay(
    frame: &mut ratatui::Frame<'_>,
    transcript_area: Rect,
    search: &TranscriptSearchState,
    theme: &Theme,
) {
    if !search.active || transcript_area.height < 3 || transcript_area.width < 12 {
        search.box_rect.set(None);
        search.prev_btn_cols.set(None);
        search.next_btn_cols.set(None);
        return;
    }

    let target_w = ((u32::from(transcript_area.width) * 40) / 100) as u16;
    let width = target_w
        .max(32)
        .min(transcript_area.width.saturating_sub(2))
        .max(12);
    let margin = u16::from(transcript_area.width > width + 1);
    let x = transcript_area
        .right()
        .saturating_sub(width)
        .saturating_sub(margin);
    let y = transcript_area
        .y
        .saturating_add(u16::from(transcript_area.height > 3));
    let area = Rect::new(x, y, width, 3);
    search.box_rect.set(Some(area));

    let border_style = theme.fg(FgToken::Border);
    let dim_style = theme.fg(FgToken::Dim);
    let text_style = theme.fg(FgToken::Text);
    let hover_style = theme.fg(FgToken::Accent).add_modifier(Modifier::BOLD);
    let inner_w = usize::from(width.saturating_sub(2));

    // Row 0: top border
    let top_line = Line::from(Span::styled(
        format!("┌{}┐", "─".repeat(inner_w)),
        border_style,
    ));

    // Row 1: query / placeholder + right-aligned N/M or "No matches"
    let result_label = if search.query.trim().is_empty() {
        String::new()
    } else if search.matches.is_empty() {
        "No matches".to_string()
    } else {
        format!("{}/{}", search.active_index + 1, search.matches.len())
    };
    let result_text = if result_label.is_empty() {
        String::new()
    } else {
        format!(
            " {} ",
            truncate_end(&result_label, inner_w.saturating_sub(3))
        )
    };
    let result_w = UnicodeWidthStr::width(result_text.as_str());
    let input_budget = inner_w.saturating_sub(result_w);

    let mut mid_spans = vec![Span::styled("│", border_style)];
    let (input_display, input_style) = if search.query.is_empty() {
        (
            format!(
                " {}",
                truncate_end("Find in transcript", input_budget.saturating_sub(1))
            ),
            dim_style,
        )
    } else {
        let shown = format!(" {}▏", search.query);
        (truncate_end(&shown, input_budget), text_style)
    };
    let input_w = UnicodeWidthStr::width(input_display.as_str());
    mid_spans.push(Span::styled(input_display, input_style));
    let pad = input_budget.saturating_sub(input_w);
    if pad > 0 {
        mid_spans.push(Span::raw(" ".repeat(pad)));
    }
    if !result_text.is_empty() {
        mid_spans.push(Span::styled(result_text, dim_style));
    }
    mid_spans.push(Span::styled("│", border_style));
    let mid_line = Line::from(mid_spans);

    // Row 2: bottom border with clickable ↑ Shift+Enter · ↓ Enter (narrow fallback: ↑ ↓)
    let mut prev_label = "↑ Shift+Enter";
    let mut next_label = "↓ Enter";
    let mut sep = " · ";
    let available_controls = inner_w.saturating_sub(3);
    let mut controls_w = UnicodeWidthStr::width(prev_label)
        + UnicodeWidthStr::width(sep)
        + UnicodeWidthStr::width(next_label);
    if controls_w > available_controls {
        prev_label = "↑";
        next_label = "↓";
        sep = " ";
        controls_w = UnicodeWidthStr::width(prev_label)
            + UnicodeWidthStr::width(sep)
            + UnicodeWidthStr::width(next_label);
    }

    let bottom_line = if controls_w <= available_controls {
        let right_rule = usize::from(inner_w > controls_w + 2);
        let left_rule = inner_w.saturating_sub(controls_w + 2 + right_rule);
        let prev_start = x + 1 + left_rule as u16 + 1;
        let prev_end = prev_start + UnicodeWidthStr::width(prev_label) as u16;
        let next_start = prev_end + UnicodeWidthStr::width(sep) as u16;
        let next_end = next_start + UnicodeWidthStr::width(next_label) as u16;
        search.prev_btn_cols.set(Some((prev_start, prev_end)));
        search.next_btn_cols.set(Some((next_start, next_end)));

        let hovered = search.hovered_dir.get();
        let prev_style = if hovered == Some(-1) {
            hover_style
        } else {
            dim_style
        };
        let next_style = if hovered == Some(1) {
            hover_style
        } else {
            dim_style
        };
        Line::from(vec![
            Span::styled(format!("└{} ", "─".repeat(left_rule)), border_style),
            Span::styled(prev_label, prev_style),
            Span::styled(sep, dim_style),
            Span::styled(next_label, next_style),
            Span::styled(format!(" {}┘", "─".repeat(right_rule)), border_style),
        ])
    } else {
        search.prev_btn_cols.set(None);
        search.next_btn_cols.set(None);
        Line::from(Span::styled(
            format!("└{}┘", "─".repeat(inner_w)),
            border_style,
        ))
    };

    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(vec![top_line, mid_line, bottom_line]).style(Style::default()),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_finds_case_insensitive_and_cross_line_matches() {
        let lines = vec![
            Line::from("Hello world"),
            Line::from("from the"),
            Line::from("hello RUST transcript"),
        ];
        let matches = find_transcript_matches(&lines, "hello");
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].segments[0].row, 0);
        assert_eq!(matches[0].segments[0].start_col, 0);
        assert_eq!(matches[0].segments[0].end_col, 5);
        assert_eq!(matches[1].segments[0].row, 2);

        let wrapped = find_transcript_matches(&lines, "world from");
        assert_eq!(wrapped.len(), 1);
        assert_eq!(wrapped[0].segments.len(), 2);
        assert_eq!(wrapped[0].segments[0].row, 0);
        assert_eq!(wrapped[0].segments[1].row, 1);
    }

    #[test]
    fn search_state_steps_and_wraps_around() {
        let lines = vec![
            Line::from("alpha one"),
            Line::from("alpha two"),
            Line::from("alpha three"),
        ];
        let mut state = TranscriptSearchState::default();
        state.open();
        state.query = "alpha".to_string();
        state.reindex(&lines);
        assert_eq!(state.matches.len(), 3);
        assert_eq!(state.active_row(), Some(0));
        assert_eq!(state.step(1), Some(1));
        assert_eq!(state.step(1), Some(2));
        assert_eq!(state.step(1), Some(0));
        assert_eq!(state.step(-1), Some(2));
    }
}
