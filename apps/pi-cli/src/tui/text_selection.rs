use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum SelectionGranularity {
    #[default]
    Character,
    Word,
    Line,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ScreenSelection {
    anchor: Position,
    focus: Position,
    dragging: bool,
    dragged: bool,
    granularity: SelectionGranularity,
    initial_range: Option<(Position, Position)>,
}

impl ScreenSelection {
    #[cfg(test)]
    pub(crate) const fn new(anchor: Position, focus: Position) -> Self {
        Self {
            anchor,
            focus,
            dragging: false,
            dragged: true,
            granularity: SelectionGranularity::Character,
            initial_range: None,
        }
    }

    pub(crate) fn begin(surface: &ScreenTextSurface, position: Position) -> Option<Self> {
        let anchor = surface.point(position)?;
        Some(Self {
            anchor,
            focus: anchor,
            dragging: true,
            dragged: false,
            granularity: SelectionGranularity::Character,
            initial_range: None,
        })
    }

    pub(crate) fn begin_word(surface: &ScreenTextSurface, position: Position) -> Option<Self> {
        let (start, end) = surface.word_range_at(position)?;
        Some(Self {
            anchor: start,
            focus: end,
            dragging: true,
            dragged: true,
            granularity: SelectionGranularity::Word,
            initial_range: Some((start, end)),
        })
    }

    pub(crate) fn begin_line(surface: &ScreenTextSurface, position: Position) -> Option<Self> {
        let (start, end) = surface.line_range_at(position)?;
        Some(Self {
            anchor: start,
            focus: end,
            dragging: true,
            dragged: true,
            granularity: SelectionGranularity::Line,
            initial_range: Some((start, end)),
        })
    }

    pub(crate) fn is_dragging(self) -> bool {
        self.dragging
    }

    pub(crate) fn drag_to(&mut self, surface: &ScreenTextSurface, position: Position) {
        if !self.dragging {
            return;
        }
        let Some(point) = surface.clamped_point(position) else {
            return;
        };
        match (self.granularity, self.initial_range) {
            (SelectionGranularity::Word, Some((init_start, init_end))) => {
                if let Some((start, end)) = surface.word_range_at(point) {
                    if (start.y, start.x) < (init_start.y, init_start.x) {
                        self.anchor = init_end;
                        self.focus = start;
                    } else {
                        self.anchor = init_start;
                        self.focus = end;
                    }
                    self.dragged = true;
                }
            }
            (SelectionGranularity::Line, Some((init_start, init_end))) => {
                if let Some((start, end)) = surface.line_range_at(point) {
                    if start.y < init_start.y {
                        self.anchor = init_end;
                        self.focus = start;
                    } else {
                        self.anchor = init_start;
                        self.focus = end;
                    }
                    self.dragged = true;
                }
            }
            _ => {
                self.focus = point;
                self.dragged = true;
            }
        }
    }

    pub(crate) fn finish(&mut self, surface: &ScreenTextSurface, position: Position) -> bool {
        if self.dragging {
            if self.granularity == SelectionGranularity::Character {
                if let Some(focus) = surface.clamped_point(position) {
                    self.focus = focus;
                }
            } else {
                self.drag_to(surface, position);
            }
        }
        self.dragging = false;
        self.dragged
    }

    /// Adjusts selection row coordinates when the viewport scrolls by `delta_rows`
    /// (`+delta` when content moves down on screen, `-delta` when content moves up).
    pub(crate) fn shift_rows(&mut self, delta_rows: isize, area: Rect) {
        if area.is_empty() || delta_rows == 0 {
            return;
        }
        let clamp_y = |y: u16| -> u16 {
            let shifted = i64::from(y).saturating_add(delta_rows as i64);
            shifted.clamp(
                i64::from(area.y),
                i64::from(area.bottom().saturating_sub(1)),
            ) as u16
        };
        self.anchor.y = clamp_y(self.anchor.y);
        if let Some((start, end)) = &mut self.initial_range {
            start.y = clamp_y(start.y);
            end.y = clamp_y(end.y);
        }
    }

    fn bounds(self) -> (Position, Position) {
        if (self.anchor.y, self.anchor.x) <= (self.focus.y, self.focus.x) {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum CellSymbol {
    Inline { bytes: [u8; 8], len: u8 },
    Heap(Box<str>),
}

impl CellSymbol {
    const EMPTY: Self = Self::Inline {
        bytes: [0; 8],
        len: 0,
    };

    #[inline]
    fn from_str(text: &str) -> Self {
        let raw = text.as_bytes();
        if raw.len() <= 8 {
            let mut bytes = [0u8; 8];
            bytes[..raw.len()].copy_from_slice(raw);
            Self::Inline {
                bytes,
                len: raw.len() as u8,
            }
        } else {
            Self::Heap(text.into())
        }
    }

    #[inline]
    fn as_str(&self) -> &str {
        match self {
            Self::Inline { bytes, len } => {
                std::str::from_utf8(&bytes[..usize::from(*len)]).unwrap_or(" ")
            }
            Self::Heap(text) => text,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SurfaceCell {
    symbol: CellSymbol,
    width: u16,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ScreenTextSurface {
    area: Rect,
    rows: Vec<Vec<SurfaceCell>>,
}

/// iTerm2 / `legacy/pi` word-selection joiner characters (`/ - + \ ~ _ .`).
fn is_word_joiner(symbol: &str) -> bool {
    matches!(symbol, "/" | "-" | "+" | "\\" | "~" | "_" | ".")
}

fn is_word_symbol(symbol: &str) -> bool {
    symbol
        .chars()
        .next()
        .is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
}

fn is_selectable_word_cell(symbol: &str) -> bool {
    is_word_symbol(symbol) || is_word_joiner(symbol)
}

impl ScreenTextSurface {
    /// Capture the complete rendered terminal frame.
    ///
    /// Keeping the area implicit prevents callers from accidentally limiting
    /// selection to one widget or layout region.
    pub(crate) fn capture(buffer: &Buffer) -> Self {
        let mut surface = Self::default();
        surface.capture_into(buffer);
        surface
    }

    /// Reuses existing row `Vec` capacities to capture a rendered `Buffer` with zero heap
    /// allocations on steady-state frames.
    pub(crate) fn capture_into(&mut self, buffer: &Buffer) {
        let area = *buffer.area();
        self.area = area;
        let width_usize = usize::from(area.width);
        let height_usize = usize::from(area.height);
        self.rows.resize_with(height_usize, Vec::new);
        if width_usize == 0 || height_usize == 0 {
            for row in &mut self.rows {
                row.clear();
            }
            return;
        }
        for (y_idx, row_cells) in buffer.content.chunks_exact(width_usize).enumerate() {
            let row = &mut self.rows[y_idx];
            row.clear();
            if row.capacity() < width_usize {
                row.reserve(width_usize - row.capacity());
            }
            let mut offset = 0usize;
            while offset < width_usize {
                let sym = row_cells[offset].symbol();
                let width = if sym.len() == 1 && sym.as_bytes()[0].is_ascii() {
                    1usize
                } else {
                    UnicodeWidthStr::width(sym).max(1).min(width_usize - offset)
                };
                row.push(SurfaceCell {
                    symbol: CellSymbol::from_str(sym),
                    width: width as u16,
                });
                for _ in 1..width {
                    row.push(SurfaceCell {
                        symbol: CellSymbol::EMPTY,
                        width: 0,
                    });
                }
                offset += width;
            }
        }
    }

    fn point(&self, position: Position) -> Option<Position> {
        (position.x >= self.area.x
            && position.x < self.area.right()
            && position.y >= self.area.y
            && position.y < self.area.bottom())
        .then(|| self.snap_to_lead(position))
    }

    fn clamped_point(&self, position: Position) -> Option<Position> {
        if self.area.is_empty() {
            return None;
        }
        let clamped = Position::new(
            position
                .x
                .clamp(self.area.x, self.area.right().saturating_sub(1)),
            position
                .y
                .clamp(self.area.y, self.area.bottom().saturating_sub(1)),
        );
        Some(self.snap_to_lead(clamped))
    }

    fn snap_to_lead(&self, position: Position) -> Position {
        let row = &self.rows[usize::from(position.y.saturating_sub(self.area.y))];
        let mut offset = position.x.saturating_sub(self.area.x);
        while offset > 0 && row[usize::from(offset)].width == 0 {
            offset = offset.saturating_sub(1);
        }
        Position::new(self.area.x.saturating_add(offset), position.y)
    }

    /// Computes word bounds at `position`, matching `legacy/pi`'s iTerm2 word joiners
    /// (`/ - + \ ~ _ .`) so paths, identifiers, and hyphenated tokens select cleanly.
    pub(crate) fn word_range_at(&self, position: Position) -> Option<(Position, Position)> {
        let point = self.point(position)?;
        let row = &self.rows[usize::from(point.y.saturating_sub(self.area.y))];
        let col = usize::from(point.x.saturating_sub(self.area.x));
        let target = row.get(col)?;
        if !is_selectable_word_cell(target.symbol.as_str()) {
            // Non-word character: select contiguous run of identical whitespace or single symbol.
            if target.symbol.as_str().trim().is_empty() {
                let mut start = col;
                while start > 0 {
                    let prev = self.lead_index(row, start - 1);
                    if row[prev].symbol.as_str().trim().is_empty() {
                        start = prev;
                    } else {
                        break;
                    }
                }
                let mut end = col;
                loop {
                    let next = end + usize::from(row[end].width.max(1));
                    if next < row.len() && row[next].symbol.as_str().trim().is_empty() {
                        end = next;
                    } else {
                        break;
                    }
                }
                return Some((
                    Position::new(self.area.x.saturating_add(start as u16), point.y),
                    Position::new(self.area.x.saturating_add(end as u16), point.y),
                ));
            }
            return Some((point, point));
        }
        let mut start = col;
        while start > 0 {
            let prev = self.lead_index(row, start - 1);
            if is_selectable_word_cell(row[prev].symbol.as_str()) {
                start = prev;
            } else {
                break;
            }
        }
        let mut end = col;
        loop {
            let next = end + usize::from(row[end].width.max(1));
            if next < row.len() && is_selectable_word_cell(row[next].symbol.as_str()) {
                end = next;
            } else {
                break;
            }
        }
        Some((
            Position::new(self.area.x.saturating_add(start as u16), point.y),
            Position::new(self.area.x.saturating_add(end as u16), point.y),
        ))
    }

    /// Computes full-line bounds for triple-click selection.
    pub(crate) fn line_range_at(&self, position: Position) -> Option<(Position, Position)> {
        let point = self.point(position)?;
        let row = &self.rows[usize::from(point.y.saturating_sub(self.area.y))];
        let last_non_space = row
            .iter()
            .enumerate()
            .rev()
            .find(|(_, cell)| cell.width > 0 && cell.symbol.as_str() != " ")
            .map(|(idx, _)| idx)
            .unwrap_or_else(|| row.len().saturating_sub(1));
        Some((
            Position::new(self.area.x, point.y),
            Position::new(self.area.x.saturating_add(last_non_space as u16), point.y),
        ))
    }

    fn lead_index(&self, row: &[SurfaceCell], mut idx: usize) -> usize {
        while idx > 0 && row[idx].width == 0 {
            idx -= 1;
        }
        idx
    }

    pub(crate) fn plain_rows(&self) -> Vec<String> {
        self.rows
            .iter()
            .map(|row| {
                let mut text = String::with_capacity(row.len());
                for cell in row {
                    if cell.width > 0 {
                        text.push_str(cell.symbol.as_str());
                    }
                }
                text
            })
            .collect()
    }

    /// Returns 0-based buffer-relative `(start_row, start_col, end_row, end_col_excl)` for a
    /// valid selection within this surface.
    pub(crate) fn selection_row_col_bounds(
        &self,
        selection: ScreenSelection,
    ) -> Option<(usize, usize, usize, usize)> {
        if self.area.is_empty() {
            return None;
        }
        let (start, end) = selection.bounds();
        if start.y < self.area.y
            || end.y >= self.area.bottom()
            || start.x < self.area.x
            || end.x >= self.area.right()
        {
            return None;
        }
        let start_row = usize::from(start.y.saturating_sub(self.area.y));
        let end_row = usize::from(end.y.saturating_sub(self.area.y));
        let start_col = usize::from(start.x.saturating_sub(self.area.x));
        let end_col_lead = usize::from(end.x.saturating_sub(self.area.x));
        let end_cell_w = usize::from(
            self.rows
                .get(end_row)
                .and_then(|row| row.get(end_col_lead))
                .map_or(1, |cell| cell.width.max(1)),
        );
        Some((start_row, start_col, end_row, end_col_lead + end_cell_w))
    }

    pub(crate) fn selected_text(&self, selection: ScreenSelection) -> Option<String> {
        if self.area.is_empty() {
            return None;
        }
        let (start, end) = selection.bounds();
        if start.y < self.area.y
            || end.y >= self.area.bottom()
            || start.x < self.area.x
            || end.x >= self.area.right()
        {
            return None;
        }

        let mut selected = Vec::with_capacity(usize::from(end.y.saturating_sub(start.y)) + 1);
        for y in start.y..=end.y {
            let from = if y == start.y { start.x } else { self.area.x };
            let through = if y == end.y {
                end.x
            } else {
                self.area.right().saturating_sub(1)
            };
            let row = &self.rows[usize::from(y.saturating_sub(self.area.y))];
            let mut text = String::new();
            for x in from..=through {
                let cell = &row[usize::from(x.saturating_sub(self.area.x))];
                if cell.width > 0 {
                    text.push_str(cell.symbol.as_str());
                }
            }
            selected.push(text.trim_end_matches(' ').to_string());
        }
        let text = selected.join("\n");
        (!text.trim().is_empty()).then_some(text)
    }

    /// Paints selection using reverse video (`Modifier::REVERSED`), toggling existing
    /// reverse state while preserving inner foreground/background/bold/italic styling
    /// (matching `legacy/pi/packages/tui/src/tui-alt-screen.ts`).
    pub(crate) fn paint(&self, buffer: &mut Buffer, selection: ScreenSelection) {
        if self.area.is_empty() {
            return;
        }
        let (start, end) = selection.bounds();
        for y in start.y..=end.y {
            if y < self.area.y || y >= self.area.bottom() {
                continue;
            }
            let from = if y == start.y { start.x } else { self.area.x }.max(self.area.x);
            let mut through = if y == end.y {
                end.x
            } else {
                self.area.right().saturating_sub(1)
            }
            .min(self.area.right().saturating_sub(1));
            let row = &self.rows[usize::from(y.saturating_sub(self.area.y))];
            let end_cell = &row[usize::from(through.saturating_sub(self.area.x))];
            through = through
                .saturating_add(end_cell.width.saturating_sub(1))
                .min(self.area.right().saturating_sub(1));
            for x in from..=through {
                if let Some(cell) = buffer.cell_mut((x, y)) {
                    let style = cell.style();
                    if style.add_modifier.contains(Modifier::REVERSED) {
                        cell.set_style(style.remove_modifier(Modifier::REVERSED));
                    } else {
                        cell.set_style(style.add_modifier(Modifier::REVERSED));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::{Color, Style};

    use super::*;

    #[test]
    fn visible_selection_copies_cross_line_unicode_without_phantom_cells() {
        let area = Rect::new(0, 0, 8, 2);
        let mut buffer = Buffer::empty(area);
        buffer.set_string(0, 0, "alpha", Style::default());
        buffer.set_string(0, 1, "中 beta", Style::default());
        let surface = ScreenTextSurface::capture(&buffer);
        let selection = ScreenSelection::new(Position::new(1, 0), Position::new(4, 1));

        assert_eq!(
            surface.selected_text(selection).as_deref(),
            Some("lpha\n中 be")
        );
    }

    #[test]
    fn drag_selection_supports_reverse_motion_and_ignores_plain_clicks() {
        let area = Rect::new(0, 0, 5, 2);
        let mut buffer = Buffer::empty(area);
        buffer.set_string(0, 0, "abcde", Style::default());
        buffer.set_string(0, 1, "中 xy", Style::default());
        let surface = ScreenTextSurface::capture(&buffer);

        let mut selection =
            ScreenSelection::begin(&surface, Position::new(4, 1)).expect("selection start");
        selection.drag_to(&surface, Position::new(1, 0));
        assert!(selection.finish(&surface, Position::new(1, 0)));
        assert_eq!(
            surface.selected_text(selection).as_deref(),
            Some("bcde\n中 xy")
        );

        let mut click = ScreenSelection::begin(&surface, Position::new(2, 0)).expect("click start");
        assert!(!click.finish(&surface, Position::new(2, 0)));
    }

    #[test]
    fn selection_paint_uses_reverse_video_preserving_cell_styles() {
        let area = Rect::new(0, 0, 5, 1);
        let mut buffer = Buffer::empty(area);
        buffer.set_string(0, 0, "hello", Style::default().fg(Color::Yellow));
        let surface = ScreenTextSurface::capture(&buffer);
        let selection = ScreenSelection::new(Position::new(1, 0), Position::new(3, 0));

        surface.paint(&mut buffer, selection);

        assert!(!buffer[(0, 0)].modifier.contains(Modifier::REVERSED));
        for x in 1..=3 {
            assert!(buffer[(x, 0)].modifier.contains(Modifier::REVERSED));
            assert_eq!(buffer[(x, 0)].fg, Color::Yellow);
        }
        assert!(!buffer[(4, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn word_and_line_selection_support_path_joiners_and_full_line() {
        let area = Rect::new(0, 0, 32, 1);
        let mut buffer = Buffer::empty(area);
        buffer.set_string(0, 0, "edit src/tui/view.rs now", Style::default());
        let surface = ScreenTextSurface::capture(&buffer);

        let word = ScreenSelection::begin_word(&surface, Position::new(10, 0)).expect("word");
        assert_eq!(
            surface.selected_text(word).as_deref(),
            Some("src/tui/view.rs")
        );

        let line = ScreenSelection::begin_line(&surface, Position::new(10, 0)).expect("line");
        assert_eq!(
            surface.selected_text(line).as_deref(),
            Some("edit src/tui/view.rs now")
        );
    }
}
