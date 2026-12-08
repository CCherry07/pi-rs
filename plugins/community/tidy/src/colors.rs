//! Semantic color resolution and time/duration formatters matching `Andy8647/pi-tidy`.

use std::borrow::Cow;

use chrono::{DateTime, Datelike, Local, Timelike};
use pi_plugin::{SemanticColor, StyleColor};

use crate::config::{TidyConfig, TidyMessageBorderColors};
use crate::icons::tool_kind_name;

/// Message surface kind for [`message_border_color`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageColorKind {
    Assistant,
    User,
    Compaction,
    Branch,
    Custom,
}

/// Parses `#rgb` or `#rrggbb` into an `(r, g, b)` tuple.
pub fn parse_hex_rgb(value: &str) -> Option<(u8, u8, u8)> {
    let body = value.trim().strip_prefix('#')?;
    match body.len() {
        3 => {
            let mut bytes = body.bytes();
            let r = hex_nibble(bytes.next()?)?;
            let g = hex_nibble(bytes.next()?)?;
            let b = hex_nibble(bytes.next()?)?;
            Some((r * 17, g * 17, b * 17))
        }
        6 => {
            let r = u8::from_str_radix(&body[0..2], 16).ok()?;
            let g = u8::from_str_radix(&body[2..4], 16).ok()?;
            let b = u8::from_str_radix(&body[4..6], 16).ok()?;
            Some((r, g, b))
        }
        _ => None,
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Maps a TS/Pi theme color token name (e.g. `"bashMode"`, `"syntaxVariable"`, `"borderMuted"`)
/// to its corresponding [`SemanticColor`].
pub fn parse_theme_token(name: &str) -> Option<SemanticColor> {
    match name.trim() {
        "text" => Some(SemanticColor::Text),
        "muted" => Some(SemanticColor::Muted),
        "dim" => Some(SemanticColor::Dim),
        "accent" => Some(SemanticColor::Accent),
        "success" => Some(SemanticColor::Success),
        "warning" => Some(SemanticColor::Warning),
        "error" => Some(SemanticColor::Error),
        "border" => Some(SemanticColor::Border),
        "borderAccent" => Some(SemanticColor::BorderAccent),
        "borderMuted" => Some(SemanticColor::BorderMuted),
        "selectedBg" => Some(SemanticColor::SelectedBg),
        "toolTitle" => Some(SemanticColor::ToolTitle),
        "toolOutput" => Some(SemanticColor::ToolOutput),
        "toolPendingBg" => Some(SemanticColor::ToolPendingBg),
        "toolSuccessBg" => Some(SemanticColor::ToolSuccessBg),
        "toolErrorBg" => Some(SemanticColor::ToolErrorBg),
        "customMessageBg" => Some(SemanticColor::CustomMessageBg),
        "customMessageText" => Some(SemanticColor::CustomMessageText),
        "customMessageLabel" => Some(SemanticColor::CustomMessageLabel),
        "bashMode" => Some(SemanticColor::BashMode),
        "mdHeading" => Some(SemanticColor::MdHeading),
        "mdLink" => Some(SemanticColor::MdLink),
        "mdLinkUrl" => Some(SemanticColor::MdLinkUrl),
        "mdCode" => Some(SemanticColor::MdCode),
        "mdCodeBlock" => Some(SemanticColor::MdCodeBlock),
        "mdQuote" => Some(SemanticColor::MdQuote),
        "mdListBullet" => Some(SemanticColor::MdListBullet),
        "toolDiffAdded" => Some(SemanticColor::ToolDiffAdded),
        "toolDiffRemoved" => Some(SemanticColor::ToolDiffRemoved),
        "toolDiffContext" => Some(SemanticColor::ToolDiffContext),
        "syntaxComment" => Some(SemanticColor::SyntaxComment),
        "syntaxKeyword" => Some(SemanticColor::SyntaxKeyword),
        "syntaxFunction" => Some(SemanticColor::SyntaxFunction),
        "syntaxVariable" => Some(SemanticColor::SyntaxVariable),
        "syntaxString" => Some(SemanticColor::SyntaxString),
        "syntaxNumber" => Some(SemanticColor::SyntaxNumber),
        "syntaxType" => Some(SemanticColor::SyntaxType),
        "syntaxOperator" => Some(SemanticColor::SyntaxOperator),
        "syntaxPunctuation" => Some(SemanticColor::SyntaxPunctuation),
        _ => None,
    }
}

/// Resolves a configured color string (theme token name or `#rgb`/`#rrggbb` hex) into a [`StyleColor`].
///
/// Unknown strings preserve a named theme slot falling back to `fallback`.
pub fn parse_style_color(value: &str, fallback: SemanticColor) -> StyleColor {
    let trimmed = value.trim();
    if let Some((r, g, b)) = parse_hex_rgb(trimmed) {
        return StyleColor::rgb(r, g, b);
    }
    if let Some(semantic) = parse_theme_token(trimmed) {
        return StyleColor::semantic(semantic);
    }
    if !trimmed.is_empty() {
        return StyleColor::Slot {
            key: Cow::Owned(trimmed.to_string()),
            fallback,
        };
    }
    StyleColor::semantic(fallback)
}

/// Resolves the color name for a tool (exact tool name, then kind name such as `"mcp"`, else `"accent"`).
pub fn tool_color_name<'a>(config: &'a TidyConfig, tool_name: &str) -> &'a str {
    config
        .tool_colors
        .get(tool_name)
        .or_else(|| {
            let kind = tool_kind_name(tool_name);
            (kind != tool_name)
                .then(|| config.tool_colors.get(kind))
                .flatten()
        })
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("accent")
}

/// Resolves the border/accent [`StyleColor`] for a tool call based on state and `config.tool_colors`.
///
/// Matches TS `pi-tidy`: pending/running -> `borderMuted`, error -> `error`,
/// success -> `toolColors[toolName] || "accent"`.
pub fn tool_border_color(
    config: &TidyConfig,
    tool_name: &str,
    is_partial: bool,
    is_error: bool,
) -> StyleColor {
    if is_partial {
        StyleColor::semantic(SemanticColor::BorderMuted)
    } else if is_error {
        StyleColor::semantic(SemanticColor::Error)
    } else {
        parse_style_color(tool_color_name(config, tool_name), SemanticColor::Accent)
    }
}

/// Resolves the resting tool identity color (used for icons & names on summary/group rows).
pub fn tool_identity_color(config: &TidyConfig, tool_name: &str) -> StyleColor {
    parse_style_color(tool_color_name(config, tool_name), SemanticColor::Accent)
}

/// Resolves the border color for a message surface from `messageBorderColors`.
pub fn message_border_color(
    colors: &TidyMessageBorderColors,
    kind: MessageColorKind,
) -> StyleColor {
    let (raw, fallback) = match kind {
        MessageColorKind::Assistant => (&colors.assistant, SemanticColor::Border),
        MessageColorKind::User => (&colors.user, SemanticColor::Border),
        MessageColorKind::Compaction => (&colors.compaction, SemanticColor::CustomMessageLabel),
        MessageColorKind::Branch => (&colors.branch, SemanticColor::MdCode),
        MessageColorKind::Custom => (&colors.custom, SemanticColor::Warning),
    };
    parse_style_color(raw, fallback)
}

/// Formats a Unix-epoch millisecond timestamp in local time matching TS `formatMessageTime`.
///
/// `auto` shows `HH:mm` when `timestamp_ms` falls on the same local calendar day as `now_ms`,
/// otherwise `MM-DD HH:mm`. Any other string replaces `YYYY`, `MM`, `M`, `DD`, `D`, `HH`, `H`, `mm`, `ss`.
pub fn format_message_time(timestamp_ms: i64, format: &str, now_ms: i64) -> String {
    let Some(utc) = DateTime::from_timestamp_millis(timestamp_ms) else {
        return String::new();
    };
    let local = utc.with_timezone(&Local);
    if format.trim() == "auto" || format.trim().is_empty() {
        let clock = format!("{:02}:{:02}", local.hour(), local.minute());
        if let Some(now_utc) = DateTime::from_timestamp_millis(now_ms) {
            let now_local = now_utc.with_timezone(&Local);
            if local.year() == now_local.year()
                && local.month() == now_local.month()
                && local.day() == now_local.day()
            {
                return clock;
            }
        }
        return format!("{:02}-{:02} {clock}", local.month(), local.day());
    }

    format_pattern_tokens(
        format,
        local.year(),
        local.month(),
        local.day(),
        local.hour(),
        local.minute(),
        local.second(),
    )
}

fn format_pattern_tokens(
    pattern: &str,
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> String {
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut rest = pattern;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("YYYY") {
            out.push_str(&format!("{year:04}"));
            rest = after;
        } else if let Some(after) = rest.strip_prefix("MM") {
            out.push_str(&format!("{month:02}"));
            rest = after;
        } else if let Some(after) = rest.strip_prefix('M') {
            out.push_str(&month.to_string());
            rest = after;
        } else if let Some(after) = rest.strip_prefix("DD") {
            out.push_str(&format!("{day:02}"));
            rest = after;
        } else if let Some(after) = rest.strip_prefix('D') {
            out.push_str(&day.to_string());
            rest = after;
        } else if let Some(after) = rest.strip_prefix("HH") {
            out.push_str(&format!("{hour:02}"));
            rest = after;
        } else if let Some(after) = rest.strip_prefix('H') {
            out.push_str(&hour.to_string());
            rest = after;
        } else if let Some(after) = rest.strip_prefix("mm") {
            out.push_str(&format!("{minute:02}"));
            rest = after;
        } else if let Some(after) = rest.strip_prefix("ss") {
            out.push_str(&format!("{second:02}"));
            rest = after;
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

/// Formats tool-row / group-row durations matching TS `tool-lines.ts` (`0.4s`, `1.2s`, `2m05s`).
pub fn format_row_duration(ms: f64) -> Option<String> {
    if !ms.is_finite() || ms < 0.0 {
        return None;
    }
    if ms < 60_000.0 {
        let tenths = (ms / 100.0).round() / 10.0;
        Some(format!("{tenths:.1}s"))
    } else {
        let minutes = (ms / 60_000.0).floor() as u64;
        let seconds = ((ms % 60_000.0) / 1000.0).round() as u64;
        if seconds >= 60 {
            Some(format!("{}m00s", minutes + 1))
        } else {
            Some(format!("{minutes}m{seconds:02}s"))
        }
    }
}

/// Formats turn durations matching TS `turn-view.ts` (`0s`, `12s`, `2m05s`, or `—`).
pub fn format_turn_duration(ms: Option<u64>) -> String {
    let Some(ms) = ms else {
        return "—".to_string();
    };
    let seconds = ((ms as f64) / 1000.0).round() as u64;
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    }
}

/// Formats mean TTFT matching TS `turn-view.ts` (`420ms`, `1.2s`, `1m05s`).
pub fn format_ttft(ms: f64) -> String {
    if ms < 1000.0 {
        format!("{}ms", ms.round() as u64)
    } else if ms < 60_000.0 {
        format!("{:.1}s", ms / 1000.0)
    } else {
        let minutes = (ms / 60_000.0).floor() as u64;
        let seconds = ((ms % 60_000.0) / 1000.0).round() as u64;
        format!("{minutes}m{seconds:02}s")
    }
}

/// Formats output throughput matching TS `turn-view.ts` (`52.4 tok/s`, `128 tok/s`).
pub fn format_tps(tps: f64) -> String {
    if tps >= 100.0 {
        format!("{} tok/s", tps.round() as u64)
    } else {
        format!("{tps:.1} tok/s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_and_theme_tokens() {
        assert_eq!(parse_hex_rgb("#abc"), Some((0xaa, 0xbb, 0xcc)));
        assert_eq!(parse_hex_rgb("#7f849c"), Some((0x7f, 0x84, 0x9c)));
        assert_eq!(parse_hex_rgb("#12345"), None);
        assert_eq!(
            parse_style_color("bashMode", SemanticColor::Accent),
            StyleColor::semantic(SemanticColor::BashMode)
        );
        assert_eq!(
            parse_style_color("#ff00aa", SemanticColor::Accent),
            StyleColor::rgb(0xff, 0x00, 0xaa)
        );
    }

    #[test]
    fn tool_border_color_tracks_state_then_tool_colors() {
        let mut cfg = TidyConfig::default();
        assert_eq!(
            tool_border_color(&cfg, "bash", true, false),
            StyleColor::semantic(SemanticColor::BorderMuted)
        );
        assert_eq!(
            tool_border_color(&cfg, "bash", false, true),
            StyleColor::semantic(SemanticColor::Error)
        );
        assert_eq!(
            tool_border_color(&cfg, "bash", false, false),
            StyleColor::semantic(SemanticColor::BashMode)
        );
        assert_eq!(
            tool_border_color(&cfg, "mcp__github__pr", false, false),
            StyleColor::semantic(SemanticColor::CustomMessageLabel)
        );
        cfg.tool_colors.clear();
        assert_eq!(
            tool_border_color(&cfg, "bash", false, false),
            StyleColor::semantic(SemanticColor::Accent)
        );
    }

    #[test]
    fn formats_pattern_tokens_and_durations() {
        assert_eq!(
            format_pattern_tokens("YYYY-MM-DD HH:mm:ss (M/D H)", 2026, 4, 7, 9, 5, 3),
            "2026-04-07 09:05:03 (4/7 9)"
        );
        assert_eq!(format_row_duration(420.0).as_deref(), Some("0.4s"));
        assert_eq!(format_row_duration(1250.0).as_deref(), Some("1.3s"));
        assert_eq!(format_row_duration(125_000.0).as_deref(), Some("2m05s"));
        assert_eq!(format_turn_duration(Some(12_400)), "12s");
        assert_eq!(format_turn_duration(None), "—");
        assert_eq!(format_ttft(420.0), "420ms");
        assert_eq!(format_tps(52.43), "52.4 tok/s");
        assert_eq!(format_tps(128.4), "128 tok/s");
    }
}
