//! Pi-compatible keyboard shortcut registry, `<agent-dir>/keybindings.json` loader,
//! and `/hotkeys` reference formatter.
//!
//! Ported from `legacy/pi/packages/coding-agent/src/core/keybindings.ts`.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum AppAction {
    Interrupt,
    Clear,
    Exit,
    Suspend,
    ThinkingCycle,
    ThinkingSave,
    ModelCycleForward,
    ModelCycleBackward,
    ModelSelect,
    ToolsExpand,
    ThinkingToggle,
    ExternalEditor,
    CopyMessage,
    FollowUp,
    Dequeue,
    PasteImage,
    SessionNew,
    SessionTree,
    SessionFork,
    SessionResume,
}

impl AppAction {
    pub(crate) const ALL: &'static [Self] = &[
        Self::Interrupt,
        Self::Clear,
        Self::Exit,
        Self::Suspend,
        Self::ThinkingCycle,
        Self::ThinkingSave,
        Self::ModelCycleForward,
        Self::ModelCycleBackward,
        Self::ModelSelect,
        Self::ToolsExpand,
        Self::ThinkingToggle,
        Self::ExternalEditor,
        Self::CopyMessage,
        Self::FollowUp,
        Self::Dequeue,
        Self::PasteImage,
        Self::SessionNew,
        Self::SessionTree,
        Self::SessionFork,
        Self::SessionResume,
    ];

    pub(crate) const fn id(self) -> &'static str {
        match self {
            Self::Interrupt => "app.interrupt",
            Self::Clear => "app.clear",
            Self::Exit => "app.exit",
            Self::Suspend => "app.suspend",
            Self::ThinkingCycle => "app.thinking.cycle",
            Self::ThinkingSave => "app.thinking.save",
            Self::ModelCycleForward => "app.model.cycleForward",
            Self::ModelCycleBackward => "app.model.cycleBackward",
            Self::ModelSelect => "app.model.select",
            Self::ToolsExpand => "app.tools.expand",
            Self::ThinkingToggle => "app.thinking.toggle",
            Self::ExternalEditor => "app.editor.external",
            Self::CopyMessage => "app.message.copy",
            Self::FollowUp => "app.message.followUp",
            Self::Dequeue => "app.message.dequeue",
            Self::PasteImage => "app.clipboard.pasteImage",
            Self::SessionNew => "app.session.new",
            Self::SessionTree => "app.session.tree",
            Self::SessionFork => "app.session.fork",
            Self::SessionResume => "app.session.resume",
        }
    }

    pub(crate) const fn description(self) -> &'static str {
        match self {
            Self::Interrupt => "Cancel or abort",
            Self::Clear => "Clear editor (or interrupt/quit when empty)",
            Self::Exit => "Exit when editor is empty",
            Self::Suspend => "Suspend to background",
            Self::ThinkingCycle => "Cycle thinking level",
            Self::ThinkingSave => "Save thinking level for current model",
            Self::ModelCycleForward => "Cycle to next model",
            Self::ModelCycleBackward => "Cycle to previous model",
            Self::ModelSelect => "Open model selector",
            Self::ToolsExpand => "Toggle tool & summary output",
            Self::ThinkingToggle => "Toggle thinking blocks",
            Self::ExternalEditor => "Open external editor ($VISUAL/$EDITOR)",
            Self::CopyMessage => "Copy selection or last assistant message",
            Self::FollowUp => "Queue follow-up message",
            Self::Dequeue => "Restore queued messages to editor",
            Self::PasteImage => "Paste image or text from clipboard",
            Self::SessionNew => "Start a new session",
            Self::SessionTree => "Open session tree",
            Self::SessionFork => "Fork current session",
            Self::SessionResume => "Resume a session",
        }
    }

    fn default_specs(self) -> Vec<KeySpec> {
        let is_windows = cfg!(windows);
        match self {
            Self::Interrupt => vec![KeySpec::new(KeyCode::Esc, KeyModifiers::NONE)],
            Self::Clear => vec![KeySpec::ctrl('c')],
            Self::Exit => vec![KeySpec::ctrl('d')],
            Self::Suspend => {
                if is_windows {
                    Vec::new()
                } else {
                    vec![KeySpec::ctrl('z')]
                }
            }
            Self::ThinkingCycle => vec![
                KeySpec::new(KeyCode::BackTab, KeyModifiers::SHIFT),
                KeySpec::new(KeyCode::BackTab, KeyModifiers::NONE),
                KeySpec::new(KeyCode::Tab, KeyModifiers::SHIFT),
            ],
            Self::ThinkingSave => vec![KeySpec::ctrl('s')],
            Self::ModelCycleForward => vec![KeySpec::ctrl('p')],
            Self::ModelCycleBackward => {
                if is_windows {
                    vec![KeySpec::alt('p')]
                } else {
                    vec![
                        KeySpec::new(
                            KeyCode::Char('p'),
                            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                        ),
                        KeySpec::new(
                            KeyCode::Char('P'),
                            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                        ),
                        KeySpec::alt('p'),
                    ]
                }
            }
            Self::ModelSelect => vec![KeySpec::ctrl('l')],
            Self::ToolsExpand => vec![KeySpec::ctrl('o')],
            Self::ThinkingToggle => vec![KeySpec::ctrl('t')],
            Self::ExternalEditor => vec![KeySpec::ctrl('g')],
            Self::CopyMessage => vec![KeySpec::ctrl('x')],
            Self::FollowUp => {
                if is_windows {
                    vec![KeySpec::ctrl('q')]
                } else {
                    vec![KeySpec::new(KeyCode::Enter, KeyModifiers::ALT)]
                }
            }
            Self::Dequeue => {
                if is_windows {
                    vec![KeySpec::alt('q')]
                } else {
                    vec![KeySpec::new(KeyCode::Up, KeyModifiers::ALT)]
                }
            }
            Self::PasteImage => {
                if is_windows {
                    vec![KeySpec::alt('v'), KeySpec::ctrl('v')]
                } else {
                    vec![KeySpec::ctrl('v')]
                }
            }
            Self::SessionNew | Self::SessionTree | Self::SessionFork | Self::SessionResume => {
                Vec::new()
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeySpec {
    pub(crate) code: KeyCode,
    pub(crate) modifiers: KeyModifiers,
}

impl KeySpec {
    pub(crate) const fn new(code: KeyCode, modifiers: KeyModifiers) -> Self {
        Self { code, modifiers }
    }

    pub(crate) const fn ctrl(ch: char) -> Self {
        Self {
            code: KeyCode::Char(ch),
            modifiers: KeyModifiers::CONTROL,
        }
    }

    pub(crate) const fn alt(ch: char) -> Self {
        Self {
            code: KeyCode::Char(ch),
            modifiers: KeyModifiers::ALT,
        }
    }

    pub(crate) fn matches(self, event: KeyEvent) -> bool {
        let relevant_mask =
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT | KeyModifiers::SUPER;
        let event_mods = event.modifiers & relevant_mask;
        match (self.code, event.code) {
            (KeyCode::BackTab, KeyCode::BackTab) => {
                let without_shift = event_mods - KeyModifiers::SHIFT;
                without_shift == (self.modifiers - KeyModifiers::SHIFT)
            }
            (KeyCode::Char(expected), KeyCode::Char(actual)) => {
                if !expected.eq_ignore_ascii_case(&actual) {
                    return false;
                }
                if self.modifiers.contains(KeyModifiers::SHIFT) {
                    // Crossterm may report uppercase Char('P') with or without SHIFT when Kitty protocol is off
                    let ctrl_alt_match = (event_mods - KeyModifiers::SHIFT)
                        == (self.modifiers - KeyModifiers::SHIFT);
                    ctrl_alt_match
                        && (event_mods.contains(KeyModifiers::SHIFT) || actual.is_ascii_uppercase())
                } else {
                    event_mods == self.modifiers && !actual.is_ascii_uppercase()
                }
            }
            (expected, actual) => expected == actual && event_mods == self.modifiers,
        }
    }

    pub(crate) fn display(self) -> String {
        let mut parts = Vec::new();
        if self.modifiers.contains(KeyModifiers::SHIFT) && !matches!(self.code, KeyCode::BackTab) {
            parts.push("shift".to_string());
        }
        if self.modifiers.contains(KeyModifiers::CONTROL) {
            parts.push("ctrl".to_string());
        }
        if self.modifiers.contains(KeyModifiers::ALT) {
            parts.push("alt".to_string());
        }
        if self.modifiers.contains(KeyModifiers::SUPER) {
            parts.push("cmd".to_string());
        }
        let key_str = match self.code {
            KeyCode::BackTab => {
                parts.insert(0, "shift".to_string());
                "tab".to_string()
            }
            KeyCode::Tab => "tab".to_string(),
            KeyCode::Enter => "enter".to_string(),
            KeyCode::Esc => "esc".to_string(),
            KeyCode::Backspace => "backspace".to_string(),
            KeyCode::Up => "up".to_string(),
            KeyCode::Down => "down".to_string(),
            KeyCode::Left => "left".to_string(),
            KeyCode::Right => "right".to_string(),
            KeyCode::PageUp => "pageup".to_string(),
            KeyCode::PageDown => "pagedown".to_string(),
            KeyCode::Home => "home".to_string(),
            KeyCode::End => "end".to_string(),
            KeyCode::Char(' ') => "space".to_string(),
            KeyCode::Char(c) => c.to_ascii_lowercase().to_string(),
            KeyCode::F(n) => format!("f{n}"),
            _ => "?".to_string(),
        };
        parts.push(key_str);
        parts.join("+")
    }
}

pub(crate) fn parse_key_id(raw: &str) -> Option<KeySpec> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    let segments = trimmed.split('+').collect::<Vec<_>>();
    let mut modifiers = KeyModifiers::NONE;
    for &modifier in &segments[..segments.len().saturating_sub(1)] {
        match modifier {
            "ctrl" | "control" => modifiers |= KeyModifiers::CONTROL,
            "alt" | "opt" | "option" | "meta" => modifiers |= KeyModifiers::ALT,
            "shift" => modifiers |= KeyModifiers::SHIFT,
            "cmd" | "super" | "win" => modifiers |= KeyModifiers::SUPER,
            _ => return None,
        }
    }
    let key_part = *segments.last()?;
    if key_part == "tab" && modifiers.contains(KeyModifiers::SHIFT) {
        return Some(KeySpec::new(KeyCode::BackTab, modifiers));
    }
    let code = match key_part {
        "esc" | "escape" => KeyCode::Esc,
        "enter" | "return" => KeyCode::Enter,
        "tab" => KeyCode::Tab,
        "space" => KeyCode::Char(' '),
        "backspace" => KeyCode::Backspace,
        "delete" => KeyCode::Delete,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "pageup" => KeyCode::PageUp,
        "pagedown" => KeyCode::PageDown,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        s if s.starts_with('f') && s.len() > 1 => {
            let num: u8 = s[1..].parse().ok()?;
            KeyCode::F(num)
        }
        s if s.chars().count() == 1 => KeyCode::Char(s.chars().next()?),
        _ => return None,
    };
    Some(KeySpec::new(code, modifiers))
}

#[derive(Clone, Debug)]
pub(crate) struct KeybindingsManager {
    bindings: BTreeMap<AppAction, Vec<KeySpec>>,
    has_unmodified_char_binding: bool,
}

impl Default for KeybindingsManager {
    fn default() -> Self {
        let mut bindings = BTreeMap::new();
        for &action in AppAction::ALL {
            bindings.insert(action, action.default_specs());
        }
        let has_unmodified_char_binding = compute_has_unmodified_char_binding(&bindings);
        Self {
            bindings,
            has_unmodified_char_binding,
        }
    }
}

fn compute_has_unmodified_char_binding(bindings: &BTreeMap<AppAction, Vec<KeySpec>>) -> bool {
    bindings.values().flatten().any(|spec| {
        matches!(spec.code, KeyCode::Char(_)) && (spec.modifiers - KeyModifiers::SHIFT).is_empty()
    })
}

impl KeybindingsManager {
    pub(crate) fn load(agent_dir: Option<&Path>) -> Self {
        let mut manager = Self::default();
        let Some(agent_dir) = agent_dir else {
            return manager;
        };
        let path = agent_dir.join("keybindings.json");
        let Ok(raw) = std::fs::read_to_string(path) else {
            return manager;
        };
        let content = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(content) else {
            return manager;
        };
        for &action in AppAction::ALL {
            let Some(entry) = map.get(action.id()) else {
                continue;
            };
            match entry {
                Value::String(single) => {
                    if let Some(spec) = parse_key_id(single) {
                        manager.bindings.insert(action, vec![spec]);
                    }
                }
                Value::Array(items) => {
                    let parsed = items
                        .iter()
                        .filter_map(Value::as_str)
                        .filter_map(parse_key_id)
                        .collect::<Vec<_>>();
                    manager.bindings.insert(action, parsed);
                }
                Value::Null => {
                    manager.bindings.insert(action, Vec::new());
                }
                _ => {}
            }
        }
        manager.has_unmodified_char_binding =
            compute_has_unmodified_char_binding(&manager.bindings);
        manager
    }

    #[inline]
    pub(crate) fn has_unmodified_char_binding(&self) -> bool {
        self.has_unmodified_char_binding
    }

    pub(crate) fn matches(&self, key: KeyEvent, action: AppAction) -> bool {
        self.bindings
            .get(&action)
            .is_some_and(|specs| specs.iter().any(|spec| spec.matches(key)))
    }

    pub(crate) fn key_text(&self, action: AppAction) -> String {
        self.bindings
            .get(&action)
            .and_then(|specs| specs.first())
            .map_or_else(|| "unbound".to_string(), |spec| spec.display())
    }

    pub(crate) fn hotkey_rows(&self) -> Vec<(String, String)> {
        let mut rows = Vec::new();
        for &action in AppAction::ALL {
            let specs = self.bindings.get(&action).cloned().unwrap_or_default();
            if specs.is_empty() {
                continue;
            }
            // Deduplicate identical display labels (e.g. BackTab variants)
            let mut labels = Vec::new();
            for spec in specs {
                let d = spec.display();
                if !labels.contains(&d) {
                    labels.push(d);
                }
            }
            rows.push((labels.join(" / "), action.description().to_string()));
        }
        rows.push((
            "ctrl+j / shift+enter".to_string(),
            "Insert newline".to_string(),
        ));
        rows.push((
            "pageup / pagedown".to_string(),
            "Scroll transcript".to_string(),
        ));
        rows.push((
            "cmd+c / ctrl+shift+c".to_string(),
            "Copy screen selection".to_string(),
        ));
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_keybindings_match_legacy_pi_shortcuts() {
        let kb = KeybindingsManager::default();
        assert!(kb.matches(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            AppAction::ToolsExpand
        ));
        assert!(kb.matches(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            AppAction::ThinkingToggle
        ));
        assert!(kb.matches(
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
            AppAction::ThinkingCycle
        ));
        assert!(kb.matches(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            AppAction::ModelCycleForward
        ));
        assert!(kb.matches(
            KeyEvent::new(
                KeyCode::Char('P'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            ),
            AppAction::ModelCycleBackward
        ));
        assert!(kb.matches(
            KeyEvent::new(KeyCode::Up, KeyModifiers::ALT),
            AppAction::Dequeue
        ));
        assert_eq!(kb.key_text(AppAction::ToolsExpand), "ctrl+o");
    }

    #[test]
    fn keybindings_json_overrides_and_unbinds_actions() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("keybindings.json"),
            r#"{ "app.tools.expand": "ctrl+e", "app.suspend": [] }"#,
        )
        .unwrap();
        let kb = KeybindingsManager::load(Some(dir.path()));
        assert_eq!(kb.key_text(AppAction::ToolsExpand), "ctrl+e");
        assert!(kb.matches(
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
            AppAction::ToolsExpand
        ));
        assert!(!kb.matches(
            KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL),
            AppAction::Suspend
        ));
    }
}
