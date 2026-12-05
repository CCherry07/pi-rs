use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use ratatui_textarea::{
    CursorMove, Input as TextAreaInput, Key as TextAreaKey, TextArea, WrapMode,
};

#[derive(Clone, Debug)]
pub(in crate::tui) struct ComposerInput {
    pub(in crate::tui) editor: TextArea<'static>,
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
        Self { editor }
    }

    pub(in crate::tui) fn text(&self) -> String {
        self.editor.lines().join("\n")
    }

    pub(in crate::tui) fn set_text(&mut self, text: impl AsRef<str>) {
        *self = Self::from_text(text.as_ref());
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
        *self = Self::default();
    }

    pub(in crate::tui) fn insert_newline(&mut self) {
        self.editor.insert_newline();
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
        self.editor.delete_char()
    }

    pub(in crate::tui) fn insert_str(&mut self, text: impl AsRef<str>) {
        self.editor.insert_str(text);
    }

    pub(in crate::tui) fn handle_key(&mut self, key: KeyEvent) -> bool {
        match (key.code, key.modifiers) {
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => self.editor.delete_line_by_head(),
            (KeyCode::Char('-' | '_'), KeyModifiers::CONTROL) => self.editor.undo(),
            (KeyCode::Char('\x08' | '\x7f'), _) => self.editor.delete_char(),
            (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT)
                if c.is_control() && c != '\n' && c != '\t' =>
            {
                false
            }
            _ => self.editor.input(textarea_input(key)),
        }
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
