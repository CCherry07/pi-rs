//! Immutable per-generation configuration and persistence port for [`crate::TidyPlugin`].

use serde::{Deserialize, Serialize};

/// Outer chrome style drawn around tool and custom-message cards when tidy mode is active.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TidyStyle {
    /// Rounded transparent box frame (`╭─ title ─╮`, `│ ... │`, `╰─────────╯`) with no fill.
    #[default]
    Rounded,
    /// Left vertical rail (`│`) with no background fill.
    Rail,
}

impl TidyStyle {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rounded => "rounded",
            Self::Rail => "rail",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "rounded" | "frame" | "box" => Some(Self::Rounded),
            "rail" => Some(Self::Rail),
            _ => None,
        }
    }
}

/// Generation-local configuration consumed by tidy presenters and `/tidy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TidyConfig {
    pub style: TidyStyle,
    pub icons: bool,
    pub group_tools: bool,
    pub always_show_tools: Vec<String>,
    pub highlight_bash: bool,
    pub bash_result_lines: usize,
    pub write_preview_lines: usize,
    pub render_markdown_read: bool,
    pub show_duration: bool,
    pub frame_messages: bool,
    pub clean_copy: bool,
}

impl Default for TidyConfig {
    fn default() -> Self {
        Self {
            style: TidyStyle::Rounded,
            icons: true,
            group_tools: true,
            always_show_tools: vec![
                "edit".to_string(),
                "hashline_edit".to_string(),
                "spawn_agent".to_string(),
            ],
            highlight_bash: true,
            bash_result_lines: 3,
            write_preview_lines: 6,
            render_markdown_read: true,
            show_duration: true,
            frame_messages: true,
            clean_copy: true,
        }
    }
}

/// Sparse configuration edit emitted by `/tidy` commands and interactive settings UI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TidyConfigPatch {
    pub style: Option<TidyStyle>,
    pub icons: Option<bool>,
    pub group_tools: Option<bool>,
    pub highlight_bash: Option<bool>,
    pub bash_result_lines: Option<usize>,
    pub write_preview_lines: Option<usize>,
    pub render_markdown_read: Option<bool>,
    pub show_duration: Option<bool>,
    pub frame_messages: Option<bool>,
    pub clean_copy: Option<bool>,
}

impl TidyConfigPatch {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// Host-injected settings persistence port for `/tidy`.
///
/// Keeping persistence behind a narrow trait lets `pi-plugin-tidy` stay domain-neutral
/// while `pi-coding` backs it with locked, atomic `settings.json` writes.
pub trait TidySettingsStore: Send + Sync {
    /// Enables or disables the `tidy` feature flag and returns a human-readable destination path.
    fn set_enabled(&self, enabled: bool) -> Result<String, String>;

    /// Applies a sparse patch to `"tidy"` settings and returns a human-readable destination path.
    fn patch_config(&self, patch: TidyConfigPatch) -> Result<String, String>;
}
