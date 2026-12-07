//! Terminal theme tokens and host color resolution for Ratatui plugins.

use ratatui_core::style::{Color, Modifier, Style};

/// Terminal color appearance active in the host TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TuiAppearance {
    Dark,
    Light,
    Ansi,
}

/// Complete Pi semantic foreground theme tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThemeToken {
    Accent,
    Border,
    BorderAccent,
    BorderMuted,
    Success,
    Error,
    Warning,
    Muted,
    Dim,
    Text,
    ThinkingText,
    ScrollbarTrack,
    ScrollbarThumb,
    SearchMatchText,
    UserMessageText,
    CustomMessageText,
    CustomMessageLabel,
    ToolTitle,
    ToolOutput,
    MdHeading,
    MdLink,
    MdLinkUrl,
    MdCode,
    MdCodeBlock,
    MdCodeBlockBorder,
    MdQuote,
    MdQuoteBorder,
    MdHr,
    MdListBullet,
    ToolDiffAdded,
    ToolDiffRemoved,
    ToolDiffContext,
    SyntaxComment,
    SyntaxKeyword,
    SyntaxFunction,
    SyntaxVariable,
    SyntaxString,
    SyntaxNumber,
    SyntaxType,
    SyntaxOperator,
    SyntaxPunctuation,
    ThinkingOff,
    ThinkingMinimal,
    ThinkingLow,
    ThinkingMedium,
    ThinkingHigh,
    ThinkingXhigh,
    ThinkingMax,
    BashMode,
}

impl ThemeToken {
    /// Parses a camelCase Pi theme JSON token key.
    pub fn from_key(key: &str) -> Option<Self> {
        Some(match key {
            "accent" => Self::Accent,
            "border" => Self::Border,
            "borderAccent" => Self::BorderAccent,
            "borderMuted" => Self::BorderMuted,
            "success" => Self::Success,
            "error" => Self::Error,
            "warning" => Self::Warning,
            "muted" => Self::Muted,
            "dim" => Self::Dim,
            "text" => Self::Text,
            "thinkingText" => Self::ThinkingText,
            "scrollbarTrack" => Self::ScrollbarTrack,
            "scrollbarThumb" => Self::ScrollbarThumb,
            "searchMatchText" => Self::SearchMatchText,
            "userMessageText" => Self::UserMessageText,
            "customMessageText" => Self::CustomMessageText,
            "customMessageLabel" => Self::CustomMessageLabel,
            "toolTitle" => Self::ToolTitle,
            "toolOutput" => Self::ToolOutput,
            "mdHeading" => Self::MdHeading,
            "mdLink" => Self::MdLink,
            "mdLinkUrl" => Self::MdLinkUrl,
            "mdCode" => Self::MdCode,
            "mdCodeBlock" => Self::MdCodeBlock,
            "mdCodeBlockBorder" => Self::MdCodeBlockBorder,
            "mdQuote" => Self::MdQuote,
            "mdQuoteBorder" => Self::MdQuoteBorder,
            "mdHr" => Self::MdHr,
            "mdListBullet" => Self::MdListBullet,
            "toolDiffAdded" => Self::ToolDiffAdded,
            "toolDiffRemoved" => Self::ToolDiffRemoved,
            "toolDiffContext" => Self::ToolDiffContext,
            "syntaxComment" => Self::SyntaxComment,
            "syntaxKeyword" => Self::SyntaxKeyword,
            "syntaxFunction" => Self::SyntaxFunction,
            "syntaxVariable" => Self::SyntaxVariable,
            "syntaxString" => Self::SyntaxString,
            "syntaxNumber" => Self::SyntaxNumber,
            "syntaxType" => Self::SyntaxType,
            "syntaxOperator" => Self::SyntaxOperator,
            "syntaxPunctuation" => Self::SyntaxPunctuation,
            "thinkingOff" => Self::ThinkingOff,
            "thinkingMinimal" => Self::ThinkingMinimal,
            "thinkingLow" => Self::ThinkingLow,
            "thinkingMedium" => Self::ThinkingMedium,
            "thinkingHigh" => Self::ThinkingHigh,
            "thinkingXhigh" => Self::ThinkingXhigh,
            "thinkingMax" => Self::ThinkingMax,
            "bashMode" => Self::BashMode,
            _ => return None,
        })
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Accent => "accent",
            Self::Border => "border",
            Self::BorderAccent => "borderAccent",
            Self::BorderMuted => "borderMuted",
            Self::Success => "success",
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Muted => "muted",
            Self::Dim => "dim",
            Self::Text => "text",
            Self::ThinkingText => "thinkingText",
            Self::ScrollbarTrack => "scrollbarTrack",
            Self::ScrollbarThumb => "scrollbarThumb",
            Self::SearchMatchText => "searchMatchText",
            Self::UserMessageText => "userMessageText",
            Self::CustomMessageText => "customMessageText",
            Self::CustomMessageLabel => "customMessageLabel",
            Self::ToolTitle => "toolTitle",
            Self::ToolOutput => "toolOutput",
            Self::MdHeading => "mdHeading",
            Self::MdLink => "mdLink",
            Self::MdLinkUrl => "mdLinkUrl",
            Self::MdCode => "mdCode",
            Self::MdCodeBlock => "mdCodeBlock",
            Self::MdCodeBlockBorder => "mdCodeBlockBorder",
            Self::MdQuote => "mdQuote",
            Self::MdQuoteBorder => "mdQuoteBorder",
            Self::MdHr => "mdHr",
            Self::MdListBullet => "mdListBullet",
            Self::ToolDiffAdded => "toolDiffAdded",
            Self::ToolDiffRemoved => "toolDiffRemoved",
            Self::ToolDiffContext => "toolDiffContext",
            Self::SyntaxComment => "syntaxComment",
            Self::SyntaxKeyword => "syntaxKeyword",
            Self::SyntaxFunction => "syntaxFunction",
            Self::SyntaxVariable => "syntaxVariable",
            Self::SyntaxString => "syntaxString",
            Self::SyntaxNumber => "syntaxNumber",
            Self::SyntaxType => "syntaxType",
            Self::SyntaxOperator => "syntaxOperator",
            Self::SyntaxPunctuation => "syntaxPunctuation",
            Self::ThinkingOff => "thinkingOff",
            Self::ThinkingMinimal => "thinkingMinimal",
            Self::ThinkingLow => "thinkingLow",
            Self::ThinkingMedium => "thinkingMedium",
            Self::ThinkingHigh => "thinkingHigh",
            Self::ThinkingXhigh => "thinkingXhigh",
            Self::ThinkingMax => "thinkingMax",
            Self::BashMode => "bashMode",
        }
    }
}

/// Complete Pi semantic background theme tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThemeBgToken {
    SelectedBg,
    SearchMatchBg,
    UserMessageBg,
    CustomMessageBg,
    ToolPendingBg,
    ToolSuccessBg,
    ToolErrorBg,
}

impl ThemeBgToken {
    pub fn from_key(key: &str) -> Option<Self> {
        Some(match key {
            "selectedBg" => Self::SelectedBg,
            "searchMatchBg" => Self::SearchMatchBg,
            "userMessageBg" => Self::UserMessageBg,
            "customMessageBg" => Self::CustomMessageBg,
            "toolPendingBg" => Self::ToolPendingBg,
            "toolSuccessBg" => Self::ToolSuccessBg,
            "toolErrorBg" => Self::ToolErrorBg,
            _ => return None,
        })
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::SelectedBg => "selectedBg",
            Self::SearchMatchBg => "searchMatchBg",
            Self::UserMessageBg => "userMessageBg",
            Self::CustomMessageBg => "customMessageBg",
            Self::ToolPendingBg => "toolPendingBg",
            Self::ToolSuccessBg => "toolSuccessBg",
            Self::ToolErrorBg => "toolErrorBg",
        }
    }
}

/// Read-only semantic color palette exposed by the host TUI to Ratatui plugins.
pub trait TuiTheme {
    fn appearance(&self) -> TuiAppearance;
    fn fg(&self, token: ThemeToken) -> Style;
    fn fg_color(&self, token: ThemeToken) -> Option<Color>;
    fn bg(&self, token: ThemeBgToken) -> Option<Color>;

    /// Resolves a theme token name (`"accent"`), hex string (`"#RRGGBB"` / `"#RGB"`),
    /// or named ANSI color into a Ratatui [`Color`].
    fn resolve_color(&self, spec: &str) -> Option<Color> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(token) = ThemeToken::from_key(trimmed) {
            return self.fg_color(token);
        }
        if let Some(bg) = ThemeBgToken::from_key(trimmed) {
            return self.bg(bg);
        }
        if let Some((r, g, b)) = parse_hex_rgb(trimmed) {
            return Some(self.rgb(r, g, b));
        }
        parse_named_ansi_color(trimmed)
    }

    /// Resolves `spec` to a foreground [`Style`], falling back to `self.fg(fallback)` if unresolved.
    fn resolve_color_or(&self, spec: &str, fallback: ThemeToken) -> Style {
        let trimmed = spec.trim();
        if let Some(token) = ThemeToken::from_key(trimmed) {
            return self.fg(token);
        }
        match self.resolve_color(trimmed) {
            Some(color) => Style::default().fg(color),
            None => self.fg(fallback),
        }
    }

    /// Resolves a semantic color from the cross-frontend presentation IR.
    fn resolve_semantic_color(&self, color: crate::SemanticColor) -> Option<Color> {
        use crate::SemanticColor as S;
        match color {
            S::Text => self.fg_color(ThemeToken::Text),
            S::Muted => self.fg_color(ThemeToken::Muted),
            S::Dim => self.fg_color(ThemeToken::Dim),
            S::Accent | S::Info => self.fg_color(ThemeToken::Accent),
            S::Success => self.fg_color(ThemeToken::Success),
            S::Warning => self.fg_color(ThemeToken::Warning),
            S::Error => self.fg_color(ThemeToken::Error),
            S::Border => self.fg_color(ThemeToken::Border),
            S::BorderAccent => self.fg_color(ThemeToken::BorderAccent),
            S::BorderMuted => self.fg_color(ThemeToken::BorderMuted),
            S::ThinkingText => self.fg_color(ThemeToken::ThinkingText),
            S::ToolTitle => self.fg_color(ThemeToken::ToolTitle),
            S::ToolOutput => self.fg_color(ThemeToken::ToolOutput),
            S::CustomMessageLabel => self.fg_color(ThemeToken::CustomMessageLabel),
            S::CustomMessageText => self.fg_color(ThemeToken::CustomMessageText),
            S::ToolPendingBg => self.bg(ThemeBgToken::ToolPendingBg),
            S::ToolSuccessBg => self.bg(ThemeBgToken::ToolSuccessBg),
            S::ToolErrorBg => self.bg(ThemeBgToken::ToolErrorBg),
            S::CustomMessageBg => self.bg(ThemeBgToken::CustomMessageBg),
            S::SelectedBg => self.bg(ThemeBgToken::SelectedBg),
            S::BashMode => self.fg_color(ThemeToken::BashMode),
            S::MdHeading => self.fg_color(ThemeToken::MdHeading),
            S::MdLink => self.fg_color(ThemeToken::MdLink),
            S::MdLinkUrl => self.fg_color(ThemeToken::MdLinkUrl),
            S::MdCode => self.fg_color(ThemeToken::MdCode),
            S::MdCodeBlock => self.fg_color(ThemeToken::MdCodeBlock),
            S::MdQuote => self.fg_color(ThemeToken::MdQuote),
            S::MdListBullet => self.fg_color(ThemeToken::MdListBullet),
            S::ToolDiffAdded => self.fg_color(ThemeToken::ToolDiffAdded),
            S::ToolDiffRemoved => self.fg_color(ThemeToken::ToolDiffRemoved),
            S::ToolDiffContext => self.fg_color(ThemeToken::ToolDiffContext),
            S::SyntaxComment => self.fg_color(ThemeToken::SyntaxComment),
            S::SyntaxKeyword => self.fg_color(ThemeToken::SyntaxKeyword),
            S::SyntaxFunction => self.fg_color(ThemeToken::SyntaxFunction),
            S::SyntaxVariable => self.fg_color(ThemeToken::SyntaxVariable),
            S::SyntaxString => self.fg_color(ThemeToken::SyntaxString),
            S::SyntaxNumber => self.fg_color(ThemeToken::SyntaxNumber),
            S::SyntaxType => self.fg_color(ThemeToken::SyntaxType),
            S::SyntaxOperator => self.fg_color(ThemeToken::SyntaxOperator),
            S::SyntaxPunctuation => self.fg_color(ThemeToken::SyntaxPunctuation),
        }
    }

    /// Resolves a [`crate::StyleColor`] (checking named slots before semantic fallback).
    fn resolve_style_color(&self, color: &crate::StyleColor) -> Option<Color> {
        match color {
            crate::StyleColor::Semantic { color } => self.resolve_semantic_color(*color),
            crate::StyleColor::Slot { key, fallback } => self
                .resolve_color(key.as_ref())
                .or_else(|| self.resolve_semantic_color(*fallback)),
            crate::StyleColor::Rgb { r, g, b } => Some(self.rgb(*r, *g, *b)),
        }
    }

    /// Resolves a [`crate::ViewStyle`] into a Ratatui [`Style`].
    fn resolve_view_style(&self, view_style: &crate::ViewStyle) -> Style {
        let mut style = Style::default();
        if let Some(fg) = view_style
            .fg
            .as_ref()
            .and_then(|c| self.resolve_style_color(c))
        {
            style = style.fg(fg);
        }
        if let Some(bg) = view_style
            .bg
            .as_ref()
            .and_then(|c| self.resolve_style_color(c))
        {
            style = style.bg(bg);
        }
        if view_style.modifiers.bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        if view_style.modifiers.italic {
            style = style.add_modifier(Modifier::ITALIC);
        }
        if view_style.modifiers.dim {
            style = style.add_modifier(Modifier::DIM);
        }
        if view_style.modifiers.underline {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        if view_style.modifiers.strikethrough {
            style = style.add_modifier(Modifier::CROSSED_OUT);
        }
        style
    }

    /// Resolves an RGB color, quantizing to 256-color palette when [`Self::quantize_256`] is true.
    fn rgb(&self, r: u8, g: u8, b: u8) -> Color {
        if self.quantize_256() {
            Color::Indexed(rgb_to_ansi256(r, g, b))
        } else {
            Color::Rgb(r, g, b)
        }
    }

    /// True when the terminal requests 256-color palette quantization instead of truecolor RGB.
    fn quantize_256(&self) -> bool {
        false
    }

    /// True when the terminal or user preference requests ASCII-only box/glyph chrome.
    fn ascii_only(&self) -> bool {
        false
    }
}

/// Parses `#RGB` or `#RRGGBB` into `(r, g, b)`.
pub fn parse_hex_rgb(spec: &str) -> Option<(u8, u8, u8)> {
    let hex = spec.strip_prefix('#')?;
    match hex.len() {
        3 => {
            let mut chars = hex.chars();
            let r = chars.next()?.to_digit(16)? as u8;
            let g = chars.next()?.to_digit(16)? as u8;
            let b = chars.next()?.to_digit(16)? as u8;
            Some((r * 17, g * 17, b * 17))
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some((r, g, b))
        }
        _ => None,
    }
}

fn parse_named_ansi_color(name: &str) -> Option<Color> {
    Some(match name.to_ascii_lowercase().as_str() {
        "black" => Color::Black,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" => Color::Magenta,
        "cyan" => Color::Cyan,
        "gray" | "grey" => Color::Gray,
        "darkgray" | "darkgrey" => Color::DarkGray,
        "lightred" => Color::LightRed,
        "lightgreen" => Color::LightGreen,
        "lightyellow" => Color::LightYellow,
        "lightblue" => Color::LightBlue,
        "lightmagenta" => Color::LightMagenta,
        "lightcyan" => Color::LightCyan,
        "white" => Color::White,
        "reset" => Color::Reset,
        _ => return None,
    })
}

/// Converts an RGB triple to its closest xterm 256-color index.
pub fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
    if r == g && g == b {
        if r < 8 {
            return 16;
        }
        if r > 248 {
            return 231;
        }
        return 232 + (((u16::from(r) - 8) * 24) / 247) as u8;
    }
    let ri = (u16::from(r) * 5 + 127) / 255;
    let gi = (u16::from(g) * 5 + 127) / 255;
    let bi = (u16::from(b) * 5 + 127) / 255;
    (16 + 36 * ri + 6 * gi + bi) as u8
}

/// Built-in default [`TuiTheme`] suitable for unit tests and standalone mock hosts.
#[derive(Debug, Clone, Copy)]
pub struct DefaultTuiTheme {
    pub appearance: TuiAppearance,
    pub quantize_256: bool,
    pub ascii_only: bool,
}

impl Default for DefaultTuiTheme {
    fn default() -> Self {
        Self {
            appearance: TuiAppearance::Dark,
            quantize_256: false,
            ascii_only: false,
        }
    }
}

impl TuiTheme for DefaultTuiTheme {
    fn appearance(&self) -> TuiAppearance {
        self.appearance
    }

    fn fg(&self, token: ThemeToken) -> Style {
        let style = match self.fg_color(token) {
            Some(color) => Style::default().fg(color),
            None => Style::default(),
        };
        if matches!(token, ThemeToken::Dim) {
            style.add_modifier(Modifier::DIM)
        } else {
            style
        }
    }

    fn fg_color(&self, token: ThemeToken) -> Option<Color> {
        Some(match token {
            ThemeToken::Accent | ThemeToken::BorderAccent | ThemeToken::CustomMessageLabel => {
                Color::Magenta
            }
            ThemeToken::Border | ThemeToken::MdLink | ThemeToken::SyntaxKeyword => Color::Blue,
            ThemeToken::BorderMuted
            | ThemeToken::Muted
            | ThemeToken::Dim
            | ThemeToken::ThinkingText
            | ThemeToken::ToolOutput
            | ThemeToken::MdLinkUrl
            | ThemeToken::MdCodeBlockBorder
            | ThemeToken::MdQuote
            | ThemeToken::MdQuoteBorder
            | ThemeToken::MdHr
            | ThemeToken::ToolDiffContext
            | ThemeToken::SyntaxComment
            | ThemeToken::SyntaxOperator
            | ThemeToken::SyntaxPunctuation
            | ThemeToken::ScrollbarTrack
            | ThemeToken::ScrollbarThumb
            | ThemeToken::SearchMatchText => Color::DarkGray,
            ThemeToken::Success
            | ThemeToken::MdCodeBlock
            | ThemeToken::ToolDiffAdded
            | ThemeToken::SyntaxNumber
            | ThemeToken::BashMode => Color::Green,
            ThemeToken::Error | ThemeToken::ToolDiffRemoved => Color::Red,
            ThemeToken::Warning | ThemeToken::MdHeading | ThemeToken::SyntaxFunction => {
                Color::Yellow
            }
            ThemeToken::Text
            | ThemeToken::UserMessageText
            | ThemeToken::CustomMessageText
            | ThemeToken::ToolTitle => Color::Reset,
            ThemeToken::MdCode | ThemeToken::MdListBullet | ThemeToken::SyntaxType => {
                Color::Magenta
            }
            ThemeToken::SyntaxVariable => Color::Cyan,
            ThemeToken::SyntaxString => Color::LightYellow,
            ThemeToken::ThinkingOff | ThemeToken::ThinkingMinimal => Color::DarkGray,
            ThemeToken::ThinkingLow => Color::Blue,
            ThemeToken::ThinkingMedium | ThemeToken::ThinkingHigh => Color::Magenta,
            ThemeToken::ThinkingXhigh | ThemeToken::ThinkingMax => Color::Red,
        })
    }

    fn bg(&self, token: ThemeBgToken) -> Option<Color> {
        if self.appearance == TuiAppearance::Ansi {
            return None;
        }
        Some(match token {
            ThemeBgToken::SelectedBg | ThemeBgToken::UserMessageBg => Color::Rgb(36, 44, 72),
            ThemeBgToken::SearchMatchBg => Color::Rgb(72, 62, 30),
            ThemeBgToken::CustomMessageBg => Color::Rgb(62, 38, 68),
            ThemeBgToken::ToolPendingBg => Color::Rgb(42, 44, 52),
            ThemeBgToken::ToolSuccessBg => Color::Rgb(30, 56, 46),
            ThemeBgToken::ToolErrorBg => Color::Rgb(64, 34, 32),
        })
    }

    fn quantize_256(&self) -> bool {
        self.quantize_256
    }

    fn ascii_only(&self) -> bool {
        self.ascii_only
    }
}
