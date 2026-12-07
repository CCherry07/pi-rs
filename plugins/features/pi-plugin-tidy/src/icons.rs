//! Complete Nerd Font icon catalog matching `Andy8647/pi-tidy` (`nvim-web-devicons` + FA/MD/Codicon).
//!
//! Purely semantic data — returns glyphs and RGB tuples without emitting ANSI escapes.

use crate::icons_data::{FILE_EXT_ALIASES, FILE_EXT_ICONS, FILE_NAME_ICONS};

/// File icon glyph and its nvim-web-devicons truecolor RGB tint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIconEntry {
    pub icon: &'static str,
    pub rgb: (u8, u8, u8),
}

pub const DEFAULT_FILE_ICON: &str = "\u{f016}"; // fa-file-o
pub const FOLDER_ICON: &str = "\u{f07b}"; // fa-folder
pub const DEFAULT_TOOL_ICON: &str = "\u{f0ad}"; // fa-wrench
pub const THOUGHT_ICON: &str = "\u{f09d1}"; // md-brain
pub const COPY_CHIP: &str = "\u{f0192}"; // md-content_copy
pub const COPIED_CHIP: &str = "\u{f00c}"; // fa-check
pub const COPY_WORD: &str = "copy";
pub const COPIED_WORD: &str = "copied";
pub const ROBOT_ICON: &str = "\u{f06a9}"; // md-robot
pub const DELEGATE_AGENT_ICON: &str = "\u{f0849}"; // md-robot-outline / subagent

/// Message surface icons matching TS `MESSAGE_ICONS`.
pub const MESSAGE_ICON_USER: &str = "\u{f007}"; // fa-user
pub const MESSAGE_ICON_COMPACTION: &str = "\u{f066}"; // fa-compress
pub const MESSAGE_ICON_BRANCH: &str = "\u{f126}"; // fa-code-fork
pub const MESSAGE_ICON_SKILL: &str = "\u{f0d0}"; // fa-magic
pub const MESSAGE_ICON_CUSTOM: &str = "\u{f12e}"; // fa-puzzle-piece

/// Message box kind for [`message_icon`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageIconKind {
    User,
    Compaction,
    Branch,
    Skill,
    Custom,
}

/// Returns the Nerd Font glyph for a message surface kind.
pub const fn message_icon(kind: MessageIconKind) -> &'static str {
    match kind {
        MessageIconKind::User => MESSAGE_ICON_USER,
        MessageIconKind::Compaction => MESSAGE_ICON_COMPACTION,
        MessageIconKind::Branch => MESSAGE_ICON_BRANCH,
        MessageIconKind::Skill => MESSAGE_ICON_SKILL,
        MessageIconKind::Custom => MESSAGE_ICON_CUSTOM,
    }
}

/// Returns the `(copy, copied)` labels used by code-block, message, and tool-path copy chips.
pub const fn chip_labels(icons: bool) -> (&'static str, &'static str) {
    if icons {
        (COPY_CHIP, COPIED_CHIP)
    } else {
        (COPY_WORD, COPIED_WORD)
    }
}

/// Looks up the nvim-web-devicons entry for a file path (exact basename first, then extension).
pub fn file_icon(path: &str) -> Option<FileIconEntry> {
    let base = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if base.is_empty() {
        return None;
    }
    if let Ok(idx) = FILE_NAME_ICONS.binary_search_by_key(&base.as_str(), |row| row.0) {
        let (_, icon, rgb) = FILE_NAME_ICONS[idx];
        return Some(FileIconEntry { icon, rgb });
    }
    let ext = base.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    if ext.is_empty() {
        return None;
    }
    let resolved = FILE_EXT_ALIASES
        .binary_search_by_key(&ext, |row| row.0)
        .ok()
        .map_or(ext, |idx| FILE_EXT_ALIASES[idx].1);
    FILE_EXT_ICONS
        .binary_search_by_key(&resolved, |row| row.0)
        .ok()
        .map(|idx| {
            let (_, icon, rgb) = FILE_EXT_ICONS[idx];
            FileIconEntry { icon, rgb }
        })
}

/// Returns the bare Nerd Font glyph for a file path, falling back to `DEFAULT_FILE_ICON`.
pub fn file_glyph(path: &str) -> &'static str {
    file_icon(path).map_or(DEFAULT_FILE_ICON, |entry| entry.icon)
}

/// Returns true when the tool's primary argument carries a file path that should show a file-type icon.
pub fn is_path_arg_tool(tool_name: &str) -> bool {
    matches!(tool_name, "read" | "edit" | "hashline_edit" | "write")
}

/// Returns the canonical kind name used for grouping & icon lookup (`mcp__server__tool` -> `mcp`).
pub fn tool_kind_name(tool_name: &str) -> &str {
    if tool_name.starts_with("mcp__") || tool_name.starts_with("mcp:") {
        "mcp"
    } else {
        tool_name
    }
}

/// Returns the Nerd Font glyph for a tool kind, falling back to the generic wrench.
pub fn tool_kind_icon(tool_name: &str) -> &'static str {
    match tool_kind_name(tool_name) {
        "bash" | "powershell" => "\u{f018d}",     // md-console
        "read" => "\u{f06e}",                     // fa-eye
        "edit" | "hashline_edit" => "\u{f044}",   // fa-edit
        "write" => "\u{f0c7}",                    // fa-floppy-o
        "codemode" => "\u{f121}",                 // fa-code
        "grep" => "\u{f002}",                     // fa-search
        "find" => "\u{f07c}",                     // fa-folder-open
        "ls" => "\u{f07b}",                       // fa-folder
        "todo" => "\u{f046}",                     // fa-check-square-o
        "subagent" | "spawn_agent" => "\u{f0c0}", // fa-users
        "mcp" => "\u{f12e}",                      // fa-puzzle-piece
        "web_search" => "\u{f0ac}",               // fa-globe
        "web_extract" => "\u{f0c1}",              // fa-link
        _ => DEFAULT_TOOL_ICON,
    }
}

/// Returns the Nerd Font glyph for an LLM provider (`openai`, `anthropic`, `deepseek`, `google`, ...).
pub fn provider_icon(provider: Option<&str>) -> &'static str {
    match provider.unwrap_or("") {
        "openai" | "openai-codex" => "\u{ec81}",
        "anthropic" => "\u{ec82}",
        "deepseek" => "\u{f18b4}",
        "google" | "google-gemini-cli" | "google-vertex" => "\u{f02ad}",
        _ => ROBOT_ICON,
    }
}

/// Formats a reply header identity: `[<provider_icon> ]<model || provider || "agent">`.
pub fn reply_label(provider: Option<&str>, model: Option<&str>, icons: bool) -> String {
    let name = model
        .filter(|s| !s.is_empty())
        .or_else(|| provider.filter(|s| !s.is_empty()))
        .unwrap_or("agent");
    if icons {
        format!("{} {name}", provider_icon(provider))
    } else {
        name.to_string()
    }
}

/// Replaces `$HOME` prefix with `~` for display in frames and tool rows.
pub fn shorten_path(path: &str) -> String {
    let home = std::env::var("HOME")
        .ok()
        .or_else(|| std::env::var("USERPROFILE").ok());
    if let Some(home) = home.filter(|h| !h.is_empty())
        && let Some(rest) = path.strip_prefix(&home)
        && (rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\'))
    {
        return format!("~{rest}");
    }
    path.to_string()
}

/// Strips a leading `cwd/` prefix when inside cwd, otherwise replaces `$HOME` with `~`.
pub fn shorten_display_path(path: &str, cwd: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if !cwd.is_empty() {
        let prefix = cwd.trim_end_matches(['/', '\\']);
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            if rest.is_empty() {
                return ".".to_string();
            }
            if let Some(rel) = rest.strip_prefix('/').or_else(|| rest.strip_prefix('\\')) {
                return rel.to_string();
            }
        }
    }
    shorten_path(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_icon_tables_are_strictly_sorted_and_resolvable() {
        assert!(FILE_EXT_ICONS.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(FILE_EXT_ALIASES.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(FILE_NAME_ICONS.windows(2).all(|w| w[0].0 < w[1].0));

        let rs = file_icon("src/lib.rs").expect("rust icon");
        assert!(!rs.icon.is_empty());
        assert!(file_icon("Cargo.toml").is_some());
        assert!(file_icon("Dockerfile").is_some());
        assert!(file_icon("README.md").is_some());
        assert!(file_icon("notes.tex").is_some());
        assert_eq!(file_glyph("no_extension_unknown_xyz"), DEFAULT_FILE_ICON);
    }

    #[test]
    fn tool_and_provider_icons_match_ts_pi_tidy() {
        assert_eq!(tool_kind_icon("bash"), "\u{f018d}");
        assert_eq!(tool_kind_icon("mcp__github__list_issues"), "\u{f12e}");
        assert_eq!(tool_kind_icon("unknown_tool"), DEFAULT_TOOL_ICON);
        assert_eq!(provider_icon(Some("anthropic")), "\u{ec82}");
        assert_eq!(provider_icon(Some("openai-codex")), "\u{ec81}");
        assert_eq!(provider_icon(Some("deepseek")), "\u{f18b4}");
        assert_eq!(provider_icon(Some("google-vertex")), "\u{f02ad}");
        assert_eq!(provider_icon(Some("custom")), ROBOT_ICON);
        assert_eq!(
            reply_label(Some("anthropic"), Some("claude-sonnet-4"), true),
            "\u{ec82} claude-sonnet-4"
        );
    }
}
