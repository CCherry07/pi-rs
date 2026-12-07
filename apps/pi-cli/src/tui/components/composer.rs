use std::cell::{Cell, RefCell};
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use ratatui_textarea::{
    CursorMove, Input as TextAreaInput, Key as TextAreaKey, TextArea, WrapMode,
};
use unicode_width::UnicodeWidthChar;

#[derive(Debug)]
pub(in crate::tui) struct ComposerInput {
    pub(in crate::tui) editor: TextArea<'static>,
    revision: u64,
    cached_text: RefCell<Option<Arc<str>>>,
    cached_rows: Cell<Option<(u16, usize)>>,
    cached_has_non_ascii: Cell<Option<bool>>,
}

impl Clone for ComposerInput {
    fn clone(&self) -> Self {
        Self {
            editor: self.editor.clone(),
            revision: self.revision,
            cached_text: RefCell::new(self.cached_text.borrow().clone()),
            cached_rows: Cell::new(self.cached_rows.get()),
            cached_has_non_ascii: Cell::new(self.cached_has_non_ascii.get()),
        }
    }
}

impl Default for ComposerInput {
    fn default() -> Self {
        Self::from_text("")
    }
}

impl ComposerInput {
    pub(in crate::tui) fn from_text(text: &str) -> Self {
        let lines = text.split('\n').map(str::to_owned).collect::<Vec<_>>();
        let mut editor = TextArea::new(lines);
        editor.set_cursor_line_style(Style::default());
        editor.set_wrap_mode(WrapMode::WordOrGlyph);
        editor.move_cursor(CursorMove::Bottom);
        editor.move_cursor(CursorMove::End);
        Self {
            editor,
            revision: 0,
            cached_text: RefCell::new(Some(Arc::from(text))),
            cached_rows: Cell::new(None),
            cached_has_non_ascii: Cell::new(Some(!text.is_ascii())),
        }
    }

    #[inline]
    fn mark_dirty(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        *self.cached_text.get_mut() = None;
        self.cached_rows.set(None);
        self.cached_has_non_ascii.set(None);
    }

    #[inline]
    pub(in crate::tui) fn revision(&self) -> u64 {
        self.revision
    }

    /// Cheap shared view of the joined composer text, cached per edit revision so repeated
    /// queries across layout, completion, and rendering avoid redundant `join("\n")` allocations.
    pub(in crate::tui) fn text_arc(&self) -> Arc<str> {
        if let Some(cached) = self.cached_text.borrow().as_ref() {
            return Arc::clone(cached);
        }
        let lines = self.editor.lines();
        let joined: Arc<str> = if lines.len() == 1 {
            Arc::from(lines[0].as_str())
        } else {
            let total_len: usize =
                lines.iter().map(String::len).sum::<usize>() + lines.len().saturating_sub(1);
            let mut buf = String::with_capacity(total_len);
            for (index, line) in lines.iter().enumerate() {
                if index > 0 {
                    buf.push('\n');
                }
                buf.push_str(line);
            }
            Arc::from(buf)
        };
        *self.cached_text.borrow_mut() = Some(Arc::clone(&joined));
        joined
    }

    pub(in crate::tui) fn text(&self) -> String {
        self.text_arc().to_string()
    }

    /// First non-whitespace character in the draft without joining lines.
    pub(in crate::tui) fn first_non_whitespace_char(&self) -> Option<char> {
        for line in self.editor.lines() {
            if let Some(ch) = line.chars().find(|ch| !ch.is_whitespace()) {
                return Some(ch);
            }
        }
        None
    }

    /// Returns true if the leading-whitespace-trimmed draft starts with `prefix` (single-line
    /// prefixes like `"/resume "` or `"/"`), without joining lines.
    pub(in crate::tui) fn starts_with_trimmed(&self, prefix: &str) -> bool {
        for line in self.editor.lines() {
            let trimmed = line.trim_start();
            if !trimmed.is_empty() {
                return trimmed.starts_with(prefix);
            }
        }
        false
    }

    /// Quick check used to decide whether the draft can possibly trigger `@file` completion
    /// without joining the whole buffer.
    pub(in crate::tui) fn last_line_may_have_at_query(&self) -> bool {
        let Some(last) = self.editor.lines().last() else {
            return false;
        };
        !last.is_empty() && !last.ends_with(char::is_whitespace) && last.contains('@')
    }

    /// Returns whether any character in the draft is non-ASCII (cached per edit revision).
    pub(in crate::tui) fn has_non_ascii(&self) -> bool {
        if let Some(cached) = self.cached_has_non_ascii.get() {
            return cached;
        }
        let non_ascii = self.editor.lines().iter().any(|line| !line.is_ascii());
        self.cached_has_non_ascii.set(Some(non_ascii));
        non_ascii
    }

    /// Visual row count (0-based max row index, matching `view::input_cursor_position`) cached per
    /// `(revision, width)` and computed directly over `editor.lines()` without joining.
    pub(in crate::tui) fn visual_max_row(&self, width: u16) -> usize {
        if let Some((cached_width, cached_row)) = self.cached_rows.get()
            && cached_width == width
        {
            return cached_row;
        }
        let width_usize = usize::from(width.max(1));
        let lines = self.editor.lines();
        let mut row = 0usize;
        for (line_idx, line) in lines.iter().enumerate() {
            if line_idx > 0 {
                row = row.saturating_add(1);
            }
            if line.is_ascii() {
                let len = line.len();
                if len >= width_usize {
                    row = row.saturating_add(len / width_usize);
                }
            } else {
                let mut column = 0usize;
                for ch in line.chars() {
                    let ch_w = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
                    if column.saturating_add(ch_w) > width_usize {
                        row = row.saturating_add(1);
                        column = 0;
                    }
                    column = column.saturating_add(ch_w);
                    if column >= width_usize {
                        row = row.saturating_add(column / width_usize);
                        column %= width_usize;
                    }
                }
            }
        }
        self.cached_rows.set(Some((width, row)));
        row
    }

    pub(in crate::tui) fn set_text(&mut self, text: impl AsRef<str>) {
        let next_rev = self.revision.wrapping_add(1);
        *self = Self::from_text(text.as_ref());
        self.revision = next_rev;
    }

    pub(in crate::tui) fn take_text(&mut self) -> String {
        let text = self.text();
        self.clear();
        text
    }

    pub(in crate::tui) fn is_empty(&self) -> bool {
        self.editor.is_empty()
    }

    pub(in crate::tui) fn clear(&mut self) {
        let next_rev = self.revision.wrapping_add(1);
        *self = Self::default();
        self.revision = next_rev;
    }

    pub(in crate::tui) fn insert_newline(&mut self) {
        self.editor.insert_newline();
        self.mark_dirty();
    }

    pub(in crate::tui) fn cursor_row(&self) -> usize {
        self.editor.cursor().0
    }

    pub(in crate::tui) fn is_cursor_on_last_line(&self) -> bool {
        self.editor.cursor().0 + 1 >= self.editor.lines().len()
    }

    pub(in crate::tui) fn ends_line_with_backslash_before_cursor(&self) -> bool {
        let cursor = self.editor.cursor();
        let (row, col) = (cursor.0, cursor.1);
        col > 0
            && self
                .editor
                .lines()
                .get(row)
                .and_then(|line| line.chars().nth(col - 1))
                == Some('\\')
    }

    pub(in crate::tui) fn delete_char_before_cursor(&mut self) -> bool {
        let changed = self.editor.delete_char();
        if changed {
            self.mark_dirty();
        }
        changed
    }

    pub(in crate::tui) fn insert_str(&mut self, text: impl AsRef<str>) {
        let s = text.as_ref();
        if s.is_empty() {
            return;
        }
        self.editor.insert_str(s);
        self.mark_dirty();
    }

    pub(in crate::tui) fn handle_key(&mut self, key: KeyEvent) -> bool {
        let modified = match (key.code, key.modifiers) {
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => self.editor.delete_line_by_head(),
            (KeyCode::Char('-' | '_'), KeyModifiers::CONTROL) => self.editor.undo(),
            (KeyCode::Char('\x08' | '\x7f'), _) => self.editor.delete_char(),
            (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT)
                if c.is_control() && c != '\n' && c != '\t' =>
            {
                false
            }
            _ => self.editor.input(textarea_input(key)),
        };
        if modified {
            self.mark_dirty();
        }
        modified
    }

    pub(in crate::tui) fn widget(&self) -> &TextArea<'static> {
        &self.editor
    }

    pub(in crate::tui) fn rendered_cursor_position(
        &self,
        area: ratatui::layout::Rect,
        buffer: &ratatui::buffer::Buffer,
    ) -> Option<ratatui::layout::Position> {
        if area.is_empty() {
            return None;
        }
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                if buffer[(x, y)]
                    .modifier
                    .contains(ratatui::style::Modifier::REVERSED)
                {
                    return Some(ratatui::layout::Position::new(x, y));
                }
            }
        }
        let screen = self.editor.screen_cursor();
        let x = area.x.saturating_add(
            u16::try_from(screen.col)
                .unwrap_or(u16::MAX)
                .min(area.width.saturating_sub(1)),
        );
        let y = area.y.saturating_add(
            u16::try_from(screen.row)
                .unwrap_or(u16::MAX)
                .min(area.height.saturating_sub(1)),
        );
        Some(ratatui::layout::Position::new(x, y))
    }
}

fn textarea_input(event: KeyEvent) -> TextAreaInput {
    let key = match event.code {
        KeyCode::Backspace => TextAreaKey::Backspace,
        KeyCode::Enter => TextAreaKey::Enter,
        KeyCode::Left => TextAreaKey::Left,
        KeyCode::Right => TextAreaKey::Right,
        KeyCode::Up => TextAreaKey::Up,
        KeyCode::Down => TextAreaKey::Down,
        KeyCode::Home => TextAreaKey::Home,
        KeyCode::End => TextAreaKey::End,
        KeyCode::PageUp => TextAreaKey::PageUp,
        KeyCode::PageDown => TextAreaKey::PageDown,
        KeyCode::Tab | KeyCode::BackTab => TextAreaKey::Tab,
        KeyCode::Delete => TextAreaKey::Delete,
        KeyCode::Insert => TextAreaKey::Null,
        KeyCode::F(number) => TextAreaKey::F(number),
        KeyCode::Char(character) => TextAreaKey::Char(character),
        KeyCode::Null | KeyCode::CapsLock | KeyCode::ScrollLock | KeyCode::NumLock => {
            TextAreaKey::Null
        }
        KeyCode::Esc => TextAreaKey::Esc,
        KeyCode::PrintScreen
        | KeyCode::Pause
        | KeyCode::Menu
        | KeyCode::KeypadBegin
        | KeyCode::Media(_)
        | KeyCode::Modifier(_) => TextAreaKey::Null,
    };
    TextAreaInput {
        key,
        ctrl: event.modifiers.contains(KeyModifiers::CONTROL),
        alt: event.modifiers.contains(KeyModifiers::ALT),
        shift: event.modifiers.contains(KeyModifiers::SHIFT),
    }
}
