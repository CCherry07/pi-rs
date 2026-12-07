//! Pi-compatible semantic theme engine (`ThemeTokens`, `dark`/`light`/`system`, and custom JSON themes).
//!
//! Mirrors `legacy/pi/packages/coding-agent/src/modes/interactive/theme/{theme-tokens,theme,dark.json,light.json}`
//! and `legacy/pi/packages/tui/src/{oklab,colors}.ts`.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use ratatui::style::{Color, Modifier, Style};
use serde_json::Value;

use super::TerminalAppearance;

pub(crate) const SYSTEM_THEME_NAME: &str = "system";

const BUILTIN_DARK_JSON: &str = r#"{
	"name": "dark",
	"appearance": "dark",
	"vars": {
		"text": "okhsl(234 3% 89%)",
		"muted": "okhsl(229 6% 67%)",
		"violet": "okhsl(295 50% 67%)",
		"blue": "okhsl(232 54% 67%)",
		"green": "okhsl(159 59% 67%)",
		"red": "okhsl(20 72% 67%)",
		"yellow": "okhsl(83 88% 67%)",
		"blueBg": "okhsl(233 41% 24%)"
	},
	"colors": {
		"accent": "violet",
		"border": "okhsl(231 57% 65%)",
		"borderAccent": "okhsl(295 53% 64%)",
		"borderMuted": "okhsl(229 8% 53%)",
		"success": "green",
		"error": "red",
		"warning": "yellow",
		"muted": "muted",
		"dim": "okhsl(229 8% 56%)",
		"text": "text",
		"thinkingText": "okhsl(226 7% 65%)",
		"selectedBg": "blueBg",
		"scrollbarTrack": "okhsl(237 7% 33%)",
		"scrollbarThumb": "okhsl(232 7% 65%)",
		"searchMatchBg": "okhsl(53 51% 24%)",
		"searchMatchText": "muted",
		"userMessageBg": "blueBg",
		"userMessageText": "text",
		"customMessageBg": "okhsl(295 42% 24%)",
		"customMessageText": "muted",
		"customMessageLabel": "violet",
		"toolPendingBg": "okhsl(229 5% 24%)",
		"toolSuccessBg": "okhsl(158 46% 25%)",
		"toolErrorBg": "okhsl(19 54% 25%)",
		"toolTitle": "text",
		"toolOutput": "muted",
		"mdHeading": "yellow",
		"mdLink": "blue",
		"mdLinkUrl": "muted",
		"mdCode": "violet",
		"mdCodeBlock": "green",
		"mdCodeBlockBorder": "muted",
		"mdQuote": "muted",
		"mdQuoteBorder": "muted",
		"mdHr": "muted",
		"mdListBullet": "violet",
		"toolDiffAdded": "green",
		"toolDiffRemoved": "red",
		"toolDiffContext": "muted",
		"syntaxComment": "muted",
		"syntaxKeyword": "blue",
		"syntaxFunction": "yellow",
		"syntaxVariable": "okhsl(202 58% 67%)",
		"syntaxString": "okhsl(52 67% 67%)",
		"syntaxNumber": "green",
		"syntaxType": "violet",
		"syntaxOperator": "muted",
		"syntaxPunctuation": "muted",
		"thinkingOff": "okhsl(229 8% 49%)",
		"thinkingMinimal": "okhsl(232 20% 52%)",
		"thinkingLow": "okhsl(232 45% 54%)",
		"thinkingMedium": "okhsl(263 59% 56%)",
		"thinkingHigh": "okhsl(295 73% 59%)",
		"thinkingXhigh": "okhsl(337 81% 61%)",
		"thinkingMax": "okhsl(20 99% 63%)",
		"bashMode": "okhsl(159 64% 65%)"
	}
}"#;

const BUILTIN_LIGHT_JSON: &str = r#"{
	"name": "light",
	"appearance": "light",
	"vars": {
		"text": "okhsl(225 5% 27%)",
		"muted": "okhsl(229 8% 47%)",
		"violet": "okhsl(295 60% 46%)",
		"blue": "okhsl(231 68% 47%)",
		"green": "okhsl(159 75% 46%)",
		"red": "okhsl(20 91% 47%)",
		"yellow": "okhsl(83 99% 47%)",
		"blueBg": "okhsl(235 19% 91%)"
	},
	"colors": {
		"accent": "violet",
		"border": "okhsl(231 67% 55%)",
		"borderAccent": "okhsl(295 59% 55%)",
		"borderMuted": "okhsl(235 7% 66%)",
		"success": "green",
		"error": "red",
		"warning": "yellow",
		"muted": "muted",
		"dim": "okhsl(229 7% 59%)",
		"text": "text",
		"thinkingText": "okhsl(234 8% 55%)",
		"selectedBg": "blueBg",
		"scrollbarTrack": "okhsl(248 3% 90%)",
		"scrollbarThumb": "okhsl(226 7% 65%)",
		"searchMatchBg": "okhsl(56 22% 91%)",
		"searchMatchText": "muted",
		"userMessageBg": "blueBg",
		"userMessageText": "text",
		"customMessageBg": "okhsl(295 25% 91%)",
		"customMessageText": "muted",
		"customMessageLabel": "violet",
		"toolPendingBg": "okhsl(248 3% 91%)",
		"toolSuccessBg": "okhsl(156 21% 91%)",
		"toolErrorBg": "okhsl(24 23% 91%)",
		"toolTitle": "text",
		"toolOutput": "muted",
		"mdHeading": "yellow",
		"mdLink": "blue",
		"mdLinkUrl": "muted",
		"mdCode": "violet",
		"mdCodeBlock": "green",
		"mdCodeBlockBorder": "muted",
		"mdQuote": "muted",
		"mdQuoteBorder": "muted",
		"mdHr": "muted",
		"mdListBullet": "violet",
		"toolDiffAdded": "green",
		"toolDiffRemoved": "red",
		"toolDiffContext": "muted",
		"syntaxComment": "muted",
		"syntaxKeyword": "blue",
		"syntaxFunction": "yellow",
		"syntaxVariable": "okhsl(203 73% 46%)",
		"syntaxString": "okhsl(52 84% 46%)",
		"syntaxNumber": "green",
		"syntaxType": "violet",
		"syntaxOperator": "muted",
		"syntaxPunctuation": "muted",
		"thinkingOff": "okhsl(223 5% 80%)",
		"thinkingMinimal": "okhsl(229 14% 78%)",
		"thinkingLow": "okhsl(232 33% 76%)",
		"thinkingMedium": "okhsl(264 48% 74%)",
		"thinkingHigh": "okhsl(295 62% 72%)",
		"thinkingXhigh": "okhsl(337 74% 70%)",
		"thinkingMax": "okhsl(20 98% 68%)",
		"bashMode": "okhsl(159 74% 55%)"
	}
}"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum FgToken {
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

impl FgToken {
    pub(crate) const ALL: &'static [Self] = &[
        Self::Accent,
        Self::Border,
        Self::BorderAccent,
        Self::BorderMuted,
        Self::Success,
        Self::Error,
        Self::Warning,
        Self::Muted,
        Self::Dim,
        Self::Text,
        Self::ThinkingText,
        Self::ScrollbarTrack,
        Self::ScrollbarThumb,
        Self::SearchMatchText,
        Self::UserMessageText,
        Self::CustomMessageText,
        Self::CustomMessageLabel,
        Self::ToolTitle,
        Self::ToolOutput,
        Self::MdHeading,
        Self::MdLink,
        Self::MdLinkUrl,
        Self::MdCode,
        Self::MdCodeBlock,
        Self::MdCodeBlockBorder,
        Self::MdQuote,
        Self::MdQuoteBorder,
        Self::MdHr,
        Self::MdListBullet,
        Self::ToolDiffAdded,
        Self::ToolDiffRemoved,
        Self::ToolDiffContext,
        Self::SyntaxComment,
        Self::SyntaxKeyword,
        Self::SyntaxFunction,
        Self::SyntaxVariable,
        Self::SyntaxString,
        Self::SyntaxNumber,
        Self::SyntaxType,
        Self::SyntaxOperator,
        Self::SyntaxPunctuation,
        Self::ThinkingOff,
        Self::ThinkingMinimal,
        Self::ThinkingLow,
        Self::ThinkingMedium,
        Self::ThinkingHigh,
        Self::ThinkingXhigh,
        Self::ThinkingMax,
        Self::BashMode,
    ];

    const fn key(self) -> &'static str {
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

    const fn fallback(self) -> Option<Self> {
        match self {
            Self::ScrollbarTrack => Some(Self::Muted),
            Self::ScrollbarThumb | Self::SearchMatchText => Some(Self::Text),
            Self::ThinkingMax => Some(Self::ThinkingXhigh),
            _ => None,
        }
    }

    const fn index(self) -> usize {
        self as usize
    }

    pub(crate) fn from_key(key: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|token| token.key() == key)
    }
}

#[allow(clippy::enum_variant_names)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum BgToken {
    SelectedBg,
    SearchMatchBg,
    UserMessageBg,
    CustomMessageBg,
    ToolPendingBg,
    ToolSuccessBg,
    ToolErrorBg,
}

impl BgToken {
    pub(crate) const ALL: &'static [Self] = &[
        Self::SelectedBg,
        Self::SearchMatchBg,
        Self::UserMessageBg,
        Self::CustomMessageBg,
        Self::ToolPendingBg,
        Self::ToolSuccessBg,
        Self::ToolErrorBg,
    ];

    const fn key(self) -> &'static str {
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

    const fn fallback(self) -> Option<Self> {
        match self {
            Self::SearchMatchBg => Some(Self::SelectedBg),
            _ => None,
        }
    }

    const fn index(self) -> usize {
        self as usize
    }

    pub(crate) fn from_key(key: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|token| token.key() == key)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ExportColors {
    pub(crate) page_bg: Option<Color>,
    pub(crate) card_bg: Option<Color>,
    pub(crate) info_bg: Option<Color>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Theme {
    pub(crate) name: String,
    pub(crate) appearance: TerminalAppearance,
    fg_colors: [Option<Color>; FgToken::ALL.len()],
    bg_colors: [Option<Color>; BgToken::ALL.len()],
    dim_tokens: [bool; FgToken::ALL.len()],
    slots: BTreeMap<String, Color>,
    quantized: bool,
    pub(crate) export: ExportColors,
    pub(crate) source_path: Option<PathBuf>,
}

impl Theme {
    pub(crate) fn from_raw_tokens(
        name: String,
        appearance: TerminalAppearance,
        fg_colors: [Option<Color>; FgToken::ALL.len()],
        bg_colors: [Option<Color>; BgToken::ALL.len()],
        dim_tokens: [bool; FgToken::ALL.len()],
    ) -> Self {
        Self {
            name,
            appearance,
            fg_colors,
            bg_colors,
            dim_tokens,
            slots: BTreeMap::new(),
            quantized: false,
            export: ExportColors::default(),
            source_path: None,
        }
    }

    pub(crate) fn clear_ansi_hues_for_pending(&mut self) {
        self.fg_colors.fill(None);
    }

    pub(crate) fn quantized_256(&self) -> Self {
        let mut copy = self.clone();
        copy.quantized = true;
        for slot in &mut copy.fg_colors {
            if let Some(Color::Rgb(r, g, b)) = *slot {
                *slot = Some(Color::Indexed(quantize_rgb_to_256(r, g, b)));
            }
        }
        for slot in &mut copy.bg_colors {
            if let Some(Color::Rgb(r, g, b)) = *slot {
                *slot = Some(Color::Indexed(quantize_rgb_to_256(r, g, b)));
            }
        }
        for color in copy.slots.values_mut() {
            if let Color::Rgb(r, g, b) = *color {
                *color = Color::Indexed(quantize_rgb_to_256(r, g, b));
            }
        }
        copy
    }
    pub(crate) fn builtin_dark() -> Self {
        Self::from_json_str("dark", BUILTIN_DARK_JSON, TerminalAppearance::Dark)
            .expect("embedded dark.json theme is valid")
    }

    pub(crate) fn builtin_light() -> Self {
        Self::from_json_str("light", BUILTIN_LIGHT_JSON, TerminalAppearance::Light)
            .expect("embedded light.json theme is valid")
    }

    pub(crate) fn system(appearance: TerminalAppearance) -> Self {
        let mut base = match appearance {
            TerminalAppearance::Dark => Self::builtin_dark(),
            TerminalAppearance::Light => Self::builtin_light(),
        };
        base.name = SYSTEM_THEME_NAME.to_string();
        base
    }

    /// Pi `indexedColors` tier (`legacy/pi/.../system-theme.ts`) for terminals that
    /// report neither an OSC 11 background nor `COLORFGBG`.
    ///
    /// Body tokens stay `None` (`Color::Reset`), secondary neutral tokens use SGR 2
    /// (`Modifier::DIM`), colored tokens use ANSI slots 1-13, and panel backgrounds
    /// stay `None` so output remains readable on both light and dark profiles.
    pub(crate) fn system_ansi(appearance: TerminalAppearance) -> Self {
        let mut fg_colors = [None; FgToken::ALL.len()];
        let mut dim_tokens = [false; FgToken::ALL.len()];
        for &token in FgToken::ALL {
            match token {
                FgToken::Text | FgToken::UserMessageText | FgToken::ToolTitle => {}
                FgToken::Muted
                | FgToken::Dim
                | FgToken::ThinkingText
                | FgToken::ToolOutput
                | FgToken::MdLinkUrl
                | FgToken::MdQuote
                | FgToken::MdQuoteBorder
                | FgToken::MdHr
                | FgToken::MdCodeBlockBorder
                | FgToken::ToolDiffContext
                | FgToken::SyntaxComment
                | FgToken::SyntaxOperator
                | FgToken::SyntaxPunctuation
                | FgToken::ScrollbarTrack
                | FgToken::ScrollbarThumb
                | FgToken::SearchMatchText
                | FgToken::BorderMuted
                | FgToken::CustomMessageText
                | FgToken::ThinkingOff => {
                    dim_tokens[token.index()] = true;
                }
                FgToken::Accent
                | FgToken::BorderAccent
                | FgToken::CustomMessageLabel
                | FgToken::MdCode
                | FgToken::MdListBullet
                | FgToken::SyntaxType
                | FgToken::SyntaxNumber
                | FgToken::ThinkingHigh => {
                    fg_colors[token.index()] = Some(Color::Indexed(5));
                }
                FgToken::Border
                | FgToken::MdLink
                | FgToken::SyntaxKeyword
                | FgToken::ThinkingMinimal
                | FgToken::ThinkingLow => {
                    fg_colors[token.index()] = Some(Color::Indexed(4));
                }
                FgToken::SyntaxVariable | FgToken::ThinkingMedium => {
                    fg_colors[token.index()] = Some(Color::Indexed(6));
                }
                FgToken::Success
                | FgToken::MdCodeBlock
                | FgToken::ToolDiffAdded
                | FgToken::BashMode
                | FgToken::SyntaxString => {
                    fg_colors[token.index()] = Some(Color::Indexed(2));
                }
                FgToken::Error | FgToken::ToolDiffRemoved | FgToken::ThinkingMax => {
                    fg_colors[token.index()] = Some(Color::Indexed(1));
                }
                FgToken::Warning | FgToken::MdHeading | FgToken::SyntaxFunction => {
                    fg_colors[token.index()] = Some(Color::Indexed(3));
                }
                FgToken::ThinkingXhigh => {
                    fg_colors[token.index()] = Some(Color::Indexed(13));
                }
            }
        }
        Self {
            name: SYSTEM_THEME_NAME.to_string(),
            appearance,
            fg_colors,
            bg_colors: [None; BgToken::ALL.len()],
            dim_tokens,
            slots: BTreeMap::new(),
            quantized: false,
            export: ExportColors::default(),
            source_path: None,
        }
    }

    pub(crate) fn resolve(
        requested: Option<&str>,
        appearance: TerminalAppearance,
        agent_dir: Option<&Path>,
        cwd: Option<&Path>,
        project_trusted: bool,
        extra_themes: &[String],
    ) -> Self {
        let raw = requested
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(SYSTEM_THEME_NAME);
        let name = if let Some((light_name, dark_name)) = parse_auto_theme_setting(raw) {
            match appearance {
                TerminalAppearance::Light => light_name,
                TerminalAppearance::Dark => dark_name,
            }
        } else {
            raw
        };
        if name.eq_ignore_ascii_case(SYSTEM_THEME_NAME) {
            return Self::system(appearance);
        }
        if name.eq_ignore_ascii_case("dark") {
            return Self::builtin_dark();
        }
        if name.eq_ignore_ascii_case("light") {
            return Self::builtin_light();
        }

        for candidate in discover_theme_files(agent_dir, cwd, project_trusted, extra_themes) {
            if candidate.name.eq_ignore_ascii_case(name)
                && let Ok(content) = std::fs::read_to_string(&candidate.path)
                && let Ok(mut theme) = Self::from_json_str(&candidate.name, &content, appearance)
            {
                theme.source_path = Some(candidate.path);
                return theme;
            }
        }

        Self::system(appearance)
    }

    pub(crate) fn from_json_str(
        fallback_name: &str,
        raw_json: &str,
        fallback_appearance: TerminalAppearance,
    ) -> Result<Self, String> {
        let content = raw_json.strip_prefix('\u{feff}').unwrap_or(raw_json);
        let document: Value = serde_json::from_str(content)
            .map_err(|error| format!("invalid theme JSON: {error}"))?;
        let object = document
            .as_object()
            .ok_or_else(|| "theme top-level value must be an object".to_string())?;
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(fallback_name)
            .to_string();
        let declared_appearance = match object.get("appearance").and_then(Value::as_str) {
            Some("dark") => Some(TerminalAppearance::Dark),
            Some("light") => Some(TerminalAppearance::Light),
            Some(other) => return Err(format!("unsupported theme appearance: {other}")),
            None => None,
        };
        let empty_vars = serde_json::Map::new();
        let vars = object
            .get("vars")
            .and_then(Value::as_object)
            .unwrap_or(&empty_vars);
        let colors = object
            .get("colors")
            .and_then(Value::as_object)
            .ok_or_else(|| "theme document missing 'colors' object".to_string())?;

        let mut fg_colors = [None; FgToken::ALL.len()];
        let mut fg_present = [false; FgToken::ALL.len()];
        let mut fg_samples = Vec::new();
        for &token in FgToken::ALL {
            if let Some(raw_value) = colors.get(token.key()) {
                let resolved = resolve_var_ref(raw_value, vars, &mut BTreeSet::new())?;
                let color = parse_theme_color(&resolved)?;
                if let Some(color) = color {
                    fg_samples.push(color);
                }
                fg_colors[token.index()] = color;
                fg_present[token.index()] = true;
            } else if token.fallback().is_none() {
                return Err(format!(
                    "missing required foreground theme token '{}'",
                    token.key()
                ));
            }
        }
        for &token in FgToken::ALL {
            if !fg_present[token.index()]
                && let Some(fallback) = token.fallback()
            {
                fg_colors[token.index()] = fg_colors[fallback.index()];
            }
        }

        let mut bg_colors = [None; BgToken::ALL.len()];
        let mut bg_present = [false; BgToken::ALL.len()];
        let mut bg_samples = Vec::new();
        for &token in BgToken::ALL {
            if let Some(raw_value) = colors.get(token.key()) {
                let resolved = resolve_var_ref(raw_value, vars, &mut BTreeSet::new())?;
                let color = parse_theme_color(&resolved)?;
                if let Some(color) = color {
                    bg_samples.push(color);
                }
                bg_colors[token.index()] = color;
                bg_present[token.index()] = true;
            } else if token.fallback().is_none() {
                return Err(format!(
                    "missing required background theme token '{}'",
                    token.key()
                ));
            }
        }
        for &token in BgToken::ALL {
            if !bg_present[token.index()]
                && let Some(fallback) = token.fallback()
            {
                bg_colors[token.index()] = bg_colors[fallback.index()];
            }
        }

        let appearance = declared_appearance
            .or_else(|| infer_appearance(&fg_samples, &bg_samples))
            .unwrap_or(fallback_appearance);

        let export = if let Some(export_obj) = object.get("export").and_then(Value::as_object) {
            let parse_export = |key: &str| -> Result<Option<Color>, String> {
                let Some(raw) = export_obj.get(key) else {
                    return Ok(None);
                };
                let resolved = resolve_var_ref(raw, vars, &mut BTreeSet::new())?;
                parse_theme_color(&resolved)
            };
            ExportColors {
                page_bg: parse_export("pageBg")?,
                card_bg: parse_export("cardBg")?,
                info_bg: parse_export("infoBg")?,
            }
        } else {
            ExportColors::default()
        };

        let mut slots = BTreeMap::new();
        if let Some(slots_obj) = object.get("slots").and_then(Value::as_object) {
            for (slot_key, raw_value) in slots_obj {
                let resolved = resolve_var_ref(raw_value, vars, &mut BTreeSet::new())?;
                if let Some(color) = parse_theme_color(&resolved)? {
                    slots.insert(slot_key.clone(), color);
                }
            }
        }

        Ok(Self {
            name,
            appearance,
            fg_colors,
            bg_colors,
            dim_tokens: [false; FgToken::ALL.len()],
            slots,
            quantized: false,
            export,
            source_path: None,
        })
    }

    pub(crate) fn fg_color(&self, token: FgToken) -> Option<Color> {
        self.fg_colors[token.index()]
    }

    pub(crate) fn bg_color(&self, token: BgToken) -> Option<Color> {
        self.bg_colors[token.index()]
    }

    pub(crate) fn fg(&self, token: FgToken) -> Style {
        let mut style = Style::default();
        if let Some(color) = self.fg_color(token) {
            style = style.fg(color);
        }
        if self.dim_tokens[token.index()]
            || (matches!(token, FgToken::Dim) && self.fg_color(token).is_none())
        {
            style = style.add_modifier(Modifier::DIM);
        }
        style
    }

    pub(crate) fn bg(&self, token: BgToken) -> Style {
        let mut style = Style::default();
        if let Some(color) = self.bg_color(token) {
            style = style.bg(color);
        }
        style
    }

    pub(crate) fn thinking_border(&self, level: &str) -> Style {
        let token = match level.trim().to_ascii_lowercase().as_str() {
            "off" | "" => FgToken::ThinkingOff,
            "minimal" => FgToken::ThinkingMinimal,
            "low" => FgToken::ThinkingLow,
            "medium" => FgToken::ThinkingMedium,
            "high" => FgToken::ThinkingHigh,
            "xhigh" => FgToken::ThinkingXhigh,
            "max" => FgToken::ThinkingMax,
            _ => FgToken::Border,
        };
        self.fg(token)
    }

    pub(crate) fn slot_color(&self, key: &str) -> Option<Color> {
        self.slots.get(key).copied()
    }

    /// Resolves a configured color string (`#rgb`, `#rrggbb`, any theme token name, or theme slot)
    /// into a Ratatui foreground [`Style`], quantizing to 256 colors when needed.
    pub(crate) fn resolve_color_name(&self, name: &str, fallback: FgToken) -> Style {
        let trimmed = name.trim();
        if let Some((r, g, b)) = pi_plugin::ratatui::parse_hex_rgb(trimmed) {
            return Style::default().fg(self.rgb_color(r, g, b));
        }
        if let Some(&slot_color) = self.slots.get(trimmed) {
            return Style::default().fg(slot_color);
        }
        if let Some(token) = FgToken::from_key(trimmed) {
            return self.fg(token);
        }
        self.fg(fallback)
    }

    /// Returns a Ratatui [`Color`] from an `(r, g, b)` triple, honoring 256-color quantization.
    pub(crate) fn rgb_color(&self, r: u8, g: u8, b: u8) -> Color {
        if self.quantized {
            Color::Indexed(quantize_rgb_to_256(r, g, b))
        } else {
            Color::Rgb(r, g, b)
        }
    }

    /// Extracts an approximate `(r, g, b)` triple for a resolved foreground token (for diff tint blending).
    pub(crate) fn fg_token_rgb(&self, token: FgToken) -> Option<(u8, u8, u8)> {
        self.fg_color(token).and_then(color_to_rgb)
    }

    pub(crate) fn resolve_style_color(
        &self,
        color: &pi_plugin::StyleColor,
        is_bg: bool,
    ) -> Option<Color> {
        match color {
            pi_plugin::StyleColor::Semantic { color: sem } => {
                if is_bg {
                    self.resolve_semantic_bg(*sem)
                } else {
                    self.fg_color(semantic_to_fg_token(*sem))
                }
            }
            pi_plugin::StyleColor::Slot { key, fallback } => {
                let raw = key.as_ref().trim();
                if let Some((r, g, b)) = pi_plugin::ratatui::parse_hex_rgb(raw) {
                    return Some(self.rgb_color(r, g, b));
                }
                if let Some(&slot_color) = self.slots.get(raw) {
                    return Some(slot_color);
                }
                if is_bg {
                    if let Some(bg_tok) = BgToken::ALL.iter().copied().find(|t| t.key() == raw) {
                        return self.bg_color(bg_tok);
                    }
                    if let Some(fg_tok) = FgToken::from_key(raw) {
                        return self.fg_color(fg_tok);
                    }
                    self.resolve_semantic_bg(*fallback)
                } else {
                    if let Some(fg_tok) = FgToken::from_key(raw) {
                        return self.fg_color(fg_tok);
                    }
                    self.fg_color(semantic_to_fg_token(*fallback))
                }
            }
            pi_plugin::StyleColor::Rgb { r, g, b } => Some(self.rgb_color(*r, *g, *b)),
        }
    }

    pub(crate) fn resolve_fg_style(&self, color: &pi_plugin::StyleColor) -> Style {
        match color {
            pi_plugin::StyleColor::Semantic { color: sem } => self.fg(semantic_to_fg_token(*sem)),
            pi_plugin::StyleColor::Slot { key, fallback } => {
                let raw = key.as_ref().trim();
                if let Some((r, g, b)) = pi_plugin::ratatui::parse_hex_rgb(raw) {
                    Style::default().fg(self.rgb_color(r, g, b))
                } else if let Some(&slot_color) = self.slots.get(raw) {
                    Style::default().fg(slot_color)
                } else if let Some(fg_tok) = FgToken::from_key(raw) {
                    self.fg(fg_tok)
                } else {
                    self.fg(semantic_to_fg_token(*fallback))
                }
            }
            pi_plugin::StyleColor::Rgb { r, g, b } => {
                Style::default().fg(self.rgb_color(*r, *g, *b))
            }
        }
    }

    pub(crate) fn resolve_view_style(&self, view_style: &pi_plugin::ViewStyle) -> Style {
        let mut style = match &view_style.fg {
            Some(fg) => self.resolve_fg_style(fg),
            None => Style::default(),
        };
        if let Some(bg) = &view_style.bg
            && let Some(color) = self.resolve_style_color(bg, true)
        {
            style = style.bg(color);
        }
        let m = view_style.modifiers;
        if m.bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        if m.italic {
            style = style.add_modifier(Modifier::ITALIC);
        }
        if m.dim {
            style = style.add_modifier(Modifier::DIM);
        }
        if m.underline {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        if m.strikethrough {
            style = style.add_modifier(Modifier::CROSSED_OUT);
        }
        style
    }

    fn resolve_semantic_bg(&self, color: pi_plugin::SemanticColor) -> Option<Color> {
        match color {
            pi_plugin::SemanticColor::SelectedBg => self.bg_color(BgToken::SelectedBg),
            pi_plugin::SemanticColor::ToolPendingBg => self.bg_color(BgToken::ToolPendingBg),
            pi_plugin::SemanticColor::ToolSuccessBg => self.bg_color(BgToken::ToolSuccessBg),
            pi_plugin::SemanticColor::ToolErrorBg => self.bg_color(BgToken::ToolErrorBg),
            pi_plugin::SemanticColor::CustomMessageBg => self.bg_color(BgToken::CustomMessageBg),
            other => self.fg_color(semantic_to_fg_token(other)),
        }
    }
}

pub(crate) fn color_to_rgb(color: Color) -> Option<(u8, u8, u8)> {
    match color {
        Color::Rgb(r, g, b) => Some((r, g, b)),
        Color::Indexed(idx) => Some(xterm256_to_rgb(idx)),
        _ => None,
    }
}

fn xterm256_to_rgb(idx: u8) -> (u8, u8, u8) {
    const ANSI16: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (128, 0, 0),
        (0, 128, 0),
        (128, 128, 0),
        (0, 0, 128),
        (128, 0, 128),
        (0, 128, 128),
        (192, 192, 192),
        (128, 128, 128),
        (255, 0, 0),
        (0, 255, 0),
        (255, 255, 0),
        (0, 0, 255),
        (255, 0, 255),
        (0, 255, 255),
        (255, 255, 255),
    ];
    const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
    if idx < 16 {
        ANSI16[usize::from(idx)]
    } else if idx < 232 {
        let n = idx - 16;
        let r = n / 36;
        let g = (n % 36) / 6;
        let b = n % 6;
        (
            CUBE[usize::from(r)],
            CUBE[usize::from(g)],
            CUBE[usize::from(b)],
        )
    } else {
        let level = 8 + (idx - 232) * 10;
        (level, level, level)
    }
}

fn semantic_to_fg_token(color: pi_plugin::SemanticColor) -> FgToken {
    match color {
        pi_plugin::SemanticColor::Text
        | pi_plugin::SemanticColor::SelectedBg
        | pi_plugin::SemanticColor::ToolPendingBg
        | pi_plugin::SemanticColor::ToolSuccessBg
        | pi_plugin::SemanticColor::ToolErrorBg
        | pi_plugin::SemanticColor::CustomMessageBg => FgToken::Text,
        pi_plugin::SemanticColor::Muted => FgToken::Muted,
        pi_plugin::SemanticColor::Dim => FgToken::Dim,
        pi_plugin::SemanticColor::Accent => FgToken::Accent,
        pi_plugin::SemanticColor::Info => FgToken::MdLink,
        pi_plugin::SemanticColor::Success => FgToken::Success,
        pi_plugin::SemanticColor::Warning => FgToken::Warning,
        pi_plugin::SemanticColor::Error => FgToken::Error,
        pi_plugin::SemanticColor::Border => FgToken::Border,
        pi_plugin::SemanticColor::BorderAccent => FgToken::BorderAccent,
        pi_plugin::SemanticColor::BorderMuted => FgToken::BorderMuted,
        pi_plugin::SemanticColor::ThinkingText => FgToken::ThinkingText,
        pi_plugin::SemanticColor::ToolTitle => FgToken::ToolTitle,
        pi_plugin::SemanticColor::ToolOutput => FgToken::ToolOutput,
        pi_plugin::SemanticColor::CustomMessageLabel => FgToken::CustomMessageLabel,
        pi_plugin::SemanticColor::CustomMessageText => FgToken::CustomMessageText,
        pi_plugin::SemanticColor::BashMode => FgToken::BashMode,
        pi_plugin::SemanticColor::MdHeading => FgToken::MdHeading,
        pi_plugin::SemanticColor::MdLink => FgToken::MdLink,
        pi_plugin::SemanticColor::MdLinkUrl => FgToken::MdLinkUrl,
        pi_plugin::SemanticColor::MdCode => FgToken::MdCode,
        pi_plugin::SemanticColor::MdCodeBlock => FgToken::MdCodeBlock,
        pi_plugin::SemanticColor::MdQuote => FgToken::MdQuote,
        pi_plugin::SemanticColor::MdListBullet => FgToken::MdListBullet,
        pi_plugin::SemanticColor::ToolDiffAdded => FgToken::ToolDiffAdded,
        pi_plugin::SemanticColor::ToolDiffRemoved => FgToken::ToolDiffRemoved,
        pi_plugin::SemanticColor::ToolDiffContext => FgToken::ToolDiffContext,
        pi_plugin::SemanticColor::SyntaxComment => FgToken::SyntaxComment,
        pi_plugin::SemanticColor::SyntaxKeyword => FgToken::SyntaxKeyword,
        pi_plugin::SemanticColor::SyntaxFunction => FgToken::SyntaxFunction,
        pi_plugin::SemanticColor::SyntaxVariable => FgToken::SyntaxVariable,
        pi_plugin::SemanticColor::SyntaxString => FgToken::SyntaxString,
        pi_plugin::SemanticColor::SyntaxNumber => FgToken::SyntaxNumber,
        pi_plugin::SemanticColor::SyntaxType => FgToken::SyntaxType,
        pi_plugin::SemanticColor::SyntaxOperator => FgToken::SyntaxOperator,
        pi_plugin::SemanticColor::SyntaxPunctuation => FgToken::SyntaxPunctuation,
    }
}

/// Parse Pi's `"lightTheme/darkTheme"` automatic appearance-pair setting.
pub(crate) fn parse_auto_theme_setting(value: &str) -> Option<(&str, &str)> {
    let trimmed = value.trim();
    let (light, dark) = trimmed.split_once('/')?;
    if dark.contains('/') {
        return None;
    }
    let light = light.trim();
    let dark = dark.trim();
    if light.is_empty() || dark.is_empty() {
        return None;
    }
    Some((light, dark))
}

/// Detect whether the terminal advertises 24-bit truecolor support.
pub(crate) fn supports_truecolor() -> bool {
    if let Ok(colorterm) = std::env::var("COLORTERM") {
        let lower = colorterm.to_ascii_lowercase();
        if lower.contains("truecolor") || lower.contains("24bit") {
            return true;
        }
    }
    if let Ok(term) = std::env::var("TERM") {
        let lower = term.to_ascii_lowercase();
        if lower.contains("direct") || lower.contains("truecolor") {
            return true;
        }
    }
    matches!(
        std::env::var("TERM_PROGRAM").as_deref(),
        Ok("iTerm.app" | "WezTerm" | "ghostty" | "kitty" | "vscode" | "WarpTerminal")
    ) || std::env::var("WT_SESSION").is_ok()
}

/// Lightweight custom-theme file stamp for hot-reloading edited theme JSON files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ThemeFileStamp {
    pub(crate) path: PathBuf,
    pub(crate) modified: Option<std::time::SystemTime>,
    pub(crate) len: u64,
}

impl ThemeFileStamp {
    pub(crate) fn capture(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            path: path.to_path_buf(),
            modified: metadata.modified().ok(),
            len: metadata.len(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiscoveredTheme {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
}

pub(crate) fn available_theme_names(
    agent_dir: Option<&Path>,
    cwd: Option<&Path>,
    project_trusted: bool,
    extra_themes: &[String],
) -> Vec<String> {
    let mut names = vec![
        SYSTEM_THEME_NAME.to_string(),
        "dark".to_string(),
        "light".to_string(),
    ];
    let mut seen: BTreeSet<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
    for discovered in discover_theme_files(agent_dir, cwd, project_trusted, extra_themes) {
        let key = discovered.name.to_ascii_lowercase();
        if seen.insert(key) {
            names.push(discovered.name);
        }
    }
    names
}

pub(crate) fn discover_theme_files(
    agent_dir: Option<&Path>,
    cwd: Option<&Path>,
    project_trusted: bool,
    extra_themes: &[String],
) -> Vec<DiscoveredTheme> {
    let mut by_name = BTreeMap::<String, DiscoveredTheme>::new();
    let mut dirs = Vec::new();
    if let Some(agent_dir) = agent_dir {
        dirs.push(agent_dir.join("themes"));
    }
    if project_trusted && let Some(cwd) = cwd {
        dirs.push(cwd.join(".pi").join("themes"));
    }
    for dir in dirs {
        collect_theme_dir(&dir, &mut by_name);
    }
    for configured in extra_themes {
        let candidate = PathBuf::from(configured);
        let resolved = if candidate.is_absolute() {
            candidate
        } else if let Some(cwd) = cwd {
            cwd.join(candidate)
        } else {
            candidate
        };
        if resolved.is_dir() {
            collect_theme_dir(&resolved, &mut by_name);
        } else if resolved.extension().is_some_and(|ext| ext == "json")
            && let Some(stem) = resolved.file_stem().and_then(|stem| stem.to_str())
        {
            by_name.insert(
                stem.to_ascii_lowercase(),
                DiscoveredTheme {
                    name: stem.to_string(),
                    path: resolved,
                },
            );
        }
    }
    by_name.into_values().collect()
}

fn collect_theme_dir(dir: &Path, out: &mut BTreeMap<String, DiscoveredTheme>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "json"))
        .collect::<Vec<_>>();
    paths.sort();
    for path in paths {
        if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
            && !stem.is_empty()
        {
            out.insert(
                stem.to_ascii_lowercase(),
                DiscoveredTheme {
                    name: stem.to_string(),
                    path,
                },
            );
        }
    }
}

#[derive(Clone, Debug)]
enum RawColorValue {
    Default,
    Indexed(u8),
    Text(String),
}

fn resolve_var_ref(
    value: &Value,
    vars: &serde_json::Map<String, Value>,
    visited: &mut BTreeSet<String>,
) -> Result<RawColorValue, String> {
    if let Some(index) = value.as_u64() {
        let index = u8::try_from(index)
            .map_err(|_| format!("ANSI color index must be 0..=255, got {index}"))?;
        return Ok(RawColorValue::Indexed(index));
    }
    let Some(text) = value.as_str() else {
        return Err(format!(
            "theme color must be string or integer, got {value}"
        ));
    };
    if text.is_empty() {
        return Ok(RawColorValue::Default);
    }
    let lower = text.to_ascii_lowercase();
    if text.starts_with('#') || lower.starts_with("okhsl(") || lower.starts_with("oklch(") {
        return Ok(RawColorValue::Text(text.to_string()));
    }
    if !visited.insert(text.to_string()) {
        return Err(format!("circular variable reference detected: {text}"));
    }
    let Some(next) = vars.get(text) else {
        return Err(format!("variable reference not found: {text}"));
    };
    let resolved = resolve_var_ref(next, vars, visited)?;
    visited.remove(text);
    Ok(resolved)
}

pub(crate) fn parse_color_str(input: &str) -> Result<Color, String> {
    let trimmed = input.trim();
    if let Some(hex) = trimmed.strip_prefix('#') {
        return parse_hex_color(hex);
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("okhsl(") && trimmed.ends_with(')') {
        let inner = &trimmed[6..trimmed.len() - 1];
        return parse_okhsl(inner);
    }
    if lower.starts_with("oklch(") && trimmed.ends_with(')') {
        let inner = &trimmed[6..trimmed.len() - 1];
        return parse_oklch(inner);
    }
    Err(format!("invalid color value: {input}"))
}

fn parse_theme_color(value: &RawColorValue) -> Result<Option<Color>, String> {
    match value {
        RawColorValue::Default => Ok(None),
        RawColorValue::Indexed(index) => Ok(Some(Color::Indexed(*index))),
        RawColorValue::Text(text) => parse_color_str(text).map(Some),
    }
}

fn parse_hex_color(hex: &str) -> Result<Color, String> {
    match hex.len() {
        3 => {
            let r =
                u8::from_str_radix(&hex[0..1], 16).map_err(|_| format!("invalid hex #{hex}"))?;
            let g =
                u8::from_str_radix(&hex[1..2], 16).map_err(|_| format!("invalid hex #{hex}"))?;
            let b =
                u8::from_str_radix(&hex[2..3], 16).map_err(|_| format!("invalid hex #{hex}"))?;
            Ok(Color::Rgb(r * 17, g * 17, b * 17))
        }
        6 => {
            let r =
                u8::from_str_radix(&hex[0..2], 16).map_err(|_| format!("invalid hex #{hex}"))?;
            let g =
                u8::from_str_radix(&hex[2..4], 16).map_err(|_| format!("invalid hex #{hex}"))?;
            let b =
                u8::from_str_radix(&hex[4..6], 16).map_err(|_| format!("invalid hex #{hex}"))?;
            Ok(Color::Rgb(r, g, b))
        }
        _ => Err(format!("invalid hex color #{hex}")),
    }
}

fn parse_number_unit(token: &str, suffix: &str) -> Result<(f64, bool), String> {
    let lower = token.to_ascii_lowercase();
    let (num_str, has_suffix) = if let Some(stripped) = lower.strip_suffix(suffix) {
        (&token[..stripped.len()], true)
    } else {
        (token, false)
    };
    let value = num_str
        .parse::<f64>()
        .map_err(|_| format!("invalid color channel '{token}'"))?;
    if !value.is_finite() {
        return Err(format!("non-finite color channel '{token}'"));
    }
    Ok((value, has_suffix))
}

fn parse_okhsl(inner: &str) -> Result<Color, String> {
    let parts = inner.split_whitespace().collect::<Vec<_>>();
    if parts.len() != 3 {
        return Err(format!("invalid okhsl({inner})"));
    }
    let (h, _) = parse_number_unit(parts[0], "deg")?;
    let (s_raw, s_pct) = parse_number_unit(parts[1], "%")?;
    let (l_raw, l_pct) = parse_number_unit(parts[2], "%")?;
    let s = if s_pct { s_raw / 100.0 } else { s_raw };
    let l = if l_pct { l_raw / 100.0 } else { l_raw };
    if !(0.0..=1.0).contains(&s) {
        return Err(format!("s must be between 0 and 1: {s}"));
    }
    if !(0.0..=1.0).contains(&l) {
        return Err(format!("l must be between 0 and 1: {l}"));
    }
    let (r, g, b) = okhsl_to_rgb(h, s, l);
    Ok(Color::Rgb(r, g, b))
}

fn parse_oklch(inner: &str) -> Result<Color, String> {
    let parts = inner.split_whitespace().collect::<Vec<_>>();
    if parts.len() != 3 {
        return Err(format!("invalid oklch({inner})"));
    }
    let (l_raw, l_pct) = parse_number_unit(parts[0], "%")?;
    let (c, has_pct) = parse_number_unit(parts[1], "%")?;
    if has_pct {
        return Err(format!("invalid oklch chroma '{}'", parts[1]));
    }
    let (h, _) = parse_number_unit(parts[2], "deg")?;
    let l = if l_pct { l_raw / 100.0 } else { l_raw };
    if !(0.0..=1.0).contains(&l) {
        return Err(format!("l must be between 0 and 1: {l}"));
    }
    if c < 0.0 {
        return Err(format!("c must not be negative: {c}"));
    }
    let hue = ((h % 360.0) + 360.0) % 360.0;
    let (r, g, b) = oklch_to_rgb(l, c, hue);
    Ok(Color::Rgb(r, g, b))
}

fn infer_appearance(fg_colors: &[Color], bg_colors: &[Color]) -> Option<TerminalAppearance> {
    let avg = |samples: &[Color]| -> Option<f64> {
        let mut sum = 0.0;
        let mut count = 0usize;
        for sample in samples {
            let (r, g, b) = match *sample {
                Color::Rgb(r, g, b) => (r, g, b),
                Color::Indexed(idx) if idx >= 16 => indexed_to_rgb(idx),
                _ => continue,
            };
            let [l, _, _] = rgb_to_oklab(r, g, b);
            sum += l;
            count += 1;
        }
        (count > 0).then(|| sum / (count as f64))
    };
    let fg = avg(fg_colors);
    let bg = avg(bg_colors);
    match (fg, bg) {
        (Some(fg), Some(bg)) => Some(if bg < fg {
            TerminalAppearance::Dark
        } else {
            TerminalAppearance::Light
        }),
        (None, Some(bg)) => Some(if bg < 0.5 {
            TerminalAppearance::Dark
        } else {
            TerminalAppearance::Light
        }),
        (Some(fg), None) => Some(if fg > 0.5 {
            TerminalAppearance::Dark
        } else {
            TerminalAppearance::Light
        }),
        (None, None) => None,
    }
}

// ============================================================================
// Björn Ottosson OKLab / OKHSL / OKLCH <-> sRGB (ported 1:1 from legacy/pi)
// ============================================================================

type Vec3 = [f64; 3];
type Mat3 = [Vec3; 3];

const LINEAR_SRGB_TO_LMS: Mat3 = [
    [
        0.412_221_469_470_762_9,
        0.536_332_537_261_734_9,
        0.051_445_993_267_502_2,
    ],
    [
        0.211_903_495_817_825_1,
        0.680_699_550_645_234_4,
        0.107_396_953_536_940_5,
    ],
    [
        0.088_302_459_190_056_4,
        0.281_718_839_136_121_5,
        0.629_978_701_673_822_2,
    ],
];

const LMS_TO_LAB: Mat3 = [
    [
        0.210_454_268_309_314,
        0.793_617_774_702_305,
        -0.004_072_043_011_619_3,
    ],
    [
        1.977_998_532_431_168_4,
        -2.428_592_242_048_58,
        0.450_593_709_617_411,
    ],
    [
        0.025_904_042_465_547_8,
        0.782_771_712_457_529_6,
        -0.808_675_754_923_077_4,
    ],
];

const LAB_TO_LMS: Mat3 = [
    [1.0, 0.396_337_777_376_174_9, 0.215_803_757_309_913_6],
    [1.0, -0.105_561_345_815_658_6, -0.063_854_172_825_813_3],
    [1.0, -0.089_484_177_529_811_9, -1.291_485_548_019_409_2],
];

const LMS_TO_LINEAR_SRGB: Mat3 = [
    [
        4.076_741_636_075_958,
        -3.307_711_539_258_063,
        0.230_969_903_182_104_3,
    ],
    [
        -1.268_437_973_285_031_5,
        2.609_757_349_287_688,
        -0.341_319_376_002_657,
    ],
    [
        -0.004_196_076_138_675_6,
        -0.703_418_617_935_936_2,
        1.707_614_694_074_611_7,
    ],
];

const SATURATION_FIT: [([f64; 2], [f64; 5]); 3] = [
    (
        [-1.881_703_1, -0.809_365_01],
        [
            1.190_862_77,
            1.765_767_28,
            0.596_626_41,
            0.755_151_97,
            0.567_712_45,
        ],
    ),
    (
        [1.814_440_8, -1.194_452_67],
        [
            0.739_565_15,
            -0.459_544_04,
            0.082_854_27,
            0.125_410_73,
            -0.145_032_04,
        ],
    ),
    (
        [0.131_107_58, 1.813_339_71],
        [
            1.357_336_52,
            -0.009_157_99,
            -1.151_302_1,
            -0.505_596_06,
            0.006_921_67,
        ],
    ),
];

const K1: f64 = 0.206;
const K2: f64 = 0.03;
const K3: f64 = (1.0 + K1) / (1.0 + K2);

fn mat_mul(m: &Mat3, [x, y, z]: Vec3) -> Vec3 {
    [
        m[0][0] * x + m[0][1] * y + m[0][2] * z,
        m[1][0] * x + m[1][1] * y + m[1][2] * z,
        m[2][0] * x + m[2][1] * y + m[2][2] * z,
    ]
}

pub(crate) fn oklab_to_okhsl_lightness(x: f64) -> f64 {
    0.5 * (K3 * x - K1 + ((K3 * x - K1).powi(2) + 4.0 * K2 * K3 * x).sqrt())
}

fn okhsl_to_oklab_lightness(x: f64) -> f64 {
    (x * x + K1 * x) / (K3 * (x + K2))
}

fn linear_to_srgb(value: f64) -> f64 {
    if value > 0.003_130_8 {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    } else {
        12.92 * value
    }
}

fn srgb_to_linear(value: f64) -> f64 {
    if value <= 0.040_45 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn oklab_to_linear_srgb(lab: Vec3) -> Vec3 {
    let lms = mat_mul(&LAB_TO_LMS, lab);
    mat_mul(
        &LMS_TO_LINEAR_SRGB,
        [lms[0].powi(3), lms[1].powi(3), lms[2].powi(3)],
    )
}

pub(crate) fn rgb_to_oklab(r: u8, g: u8, b: u8) -> Vec3 {
    let linear = [
        srgb_to_linear(f64::from(r) / 255.0),
        srgb_to_linear(f64::from(g) / 255.0),
        srgb_to_linear(f64::from(b) / 255.0),
    ];
    let lms = mat_mul(&LINEAR_SRGB_TO_LMS, linear);
    mat_mul(&LMS_TO_LAB, [lms[0].cbrt(), lms[1].cbrt(), lms[2].cbrt()])
}

pub(crate) fn rgb_to_oklch(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let [l, a, b_ch] = rgb_to_oklab(r, g, b);
    let c = a.hypot(b_ch);
    let h = if c < 1e-9 {
        0.0
    } else {
        (b_ch.atan2(a).to_degrees() + 360.0) % 360.0
    };
    (l, c, h)
}

pub(crate) fn rgb_to_okhsl(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let [l_lab, lab_a, lab_b] = rgb_to_oklab(r, g, b);
    let chroma = lab_a.hypot(lab_b);
    let lightness = oklab_to_okhsl_lightness(l_lab);
    if chroma < 1e-9 || lightness <= 0.0 || lightness >= 1.0 {
        return (0.0, 0.0, lightness);
    }
    let hue = (lab_b.atan2(lab_a).to_degrees() + 360.0) % 360.0;
    let (c0, c_mid, c_max) = chroma_stops(l_lab, lab_a / chroma, lab_b / chroma);
    let saturation = if chroma < c_mid {
        let k1 = 0.8 * c0;
        0.8 * (chroma / (k1 + (1.0 - k1 / c_mid) * chroma))
    } else {
        let k1 = (0.2 * c_mid.powi(2) * 1.25_f64.powi(2)) / c0;
        let offset = chroma - c_mid;
        0.8 + 0.2 * (offset / (k1 + (1.0 - k1 / (c_max - c_mid)) * offset))
    };
    (hue, saturation.clamp(0.0, 1.0), lightness)
}

/// Quantize an sRGB triplet to the nearest xterm 256-color palette slot (16..=255).
pub(crate) fn quantize_rgb_to_256(r: u8, g: u8, b: u8) -> u8 {
    const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let nearest_cube = |v: u8| -> usize {
        CUBE.iter()
            .enumerate()
            .min_by_key(|(_, c)| v.abs_diff(**c))
            .map_or(0, |(idx, _)| idx)
    };
    let ri = nearest_cube(r);
    let gi = nearest_cube(g);
    let bi = nearest_cube(b);
    let cube_idx = 16 + (36 * ri + 6 * gi + bi) as u8;
    let dist_sq = |a: (u8, u8, u8), c: (u8, u8, u8)| -> i32 {
        let dr = i32::from(a.0) - i32::from(c.0);
        let dg = i32::from(a.1) - i32::from(c.1);
        let db = i32::from(a.2) - i32::from(c.2);
        dr * dr + dg * dg + db * db
    };
    let cube_rgb = (CUBE[ri], CUBE[gi], CUBE[bi]);
    let gray_avg = ((u16::from(r) + u16::from(g) + u16::from(b)) / 3) as u8;
    let gray_slot = ((i32::from(gray_avg) - 8).clamp(0, 230) as u8 + 5) / 10;
    let gray_slot = gray_slot.min(23);
    let gray_val = 8 + gray_slot * 10;
    let gray_idx = 232 + gray_slot;
    if dist_sq((r, g, b), (gray_val, gray_val, gray_val)) < dist_sq((r, g, b), cube_rgb) {
        gray_idx
    } else {
        cube_idx
    }
}

fn linear_srgb_to_rgb(linear: Vec3) -> (u8, u8, u8) {
    let channel = |v: f64| -> u8 { (linear_to_srgb(v).clamp(0.0, 1.0) * 255.0).round() as u8 };
    (channel(linear[0]), channel(linear[1]), channel(linear[2]))
}

fn lms_slopes(a: f64, b: f64) -> Vec3 {
    [
        LAB_TO_LMS[0][1] * a + LAB_TO_LMS[0][2] * b,
        LAB_TO_LMS[1][1] * a + LAB_TO_LMS[1][2] * b,
        LAB_TO_LMS[2][1] * a + LAB_TO_LMS[2][2] * b,
    ]
}

fn dot3(a: Vec3, b: Vec3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn max_saturation(a: f64, b: f64) -> f64 {
    let channel = SATURATION_FIT
        .iter()
        .enumerate()
        .find_map(|(idx, ([x, y], _))| (idx == 2 || x * a + y * b > 1.0).then_some(idx))
        .unwrap_or(2);
    let [k0, k1, k2, k3, k4] = SATURATION_FIT[channel].1;
    let weights = LMS_TO_LINEAR_SRGB[channel];
    let saturation = k0 + k1 * a + k2 * b + k3 * a * a + k4 * a * b;
    let slopes = lms_slopes(a, b);
    let base = [
        1.0 + saturation * slopes[0],
        1.0 + saturation * slopes[1],
        1.0 + saturation * slopes[2],
    ];
    let f = dot3(weights, [base[0].powi(3), base[1].powi(3), base[2].powi(3)]);
    let f1 = dot3(
        weights,
        [
            3.0 * slopes[0] * base[0].powi(2),
            3.0 * slopes[1] * base[1].powi(2),
            3.0 * slopes[2] * base[2].powi(2),
        ],
    );
    let f2 = dot3(
        weights,
        [
            6.0 * slopes[0].powi(2) * base[0],
            6.0 * slopes[1].powi(2) * base[1],
            6.0 * slopes[2].powi(2) * base[2],
        ],
    );
    saturation - (f * f1) / (f1 * f1 - 0.5 * f * f2)
}

fn cusp(a: f64, b: f64) -> (f64, f64) {
    let saturation = max_saturation(a, b);
    let linear = oklab_to_linear_srgb([1.0, saturation * a, saturation * b]);
    let max_channel = linear[0].max(linear[1]).max(linear[2]);
    let lightness = (1.0 / max_channel).cbrt();
    (lightness, lightness * saturation)
}

fn max_chroma(a: f64, b: f64, lightness: f64, (cusp_l, cusp_c): (f64, f64)) -> f64 {
    if lightness <= cusp_l {
        return (cusp_c * lightness) / cusp_l;
    }
    let t = (cusp_c * (lightness - 1.0)) / (cusp_l - 1.0);
    let slopes = lms_slopes(a, b);
    let lms = [
        lightness + t * slopes[0],
        lightness + t * slopes[1],
        lightness + t * slopes[2],
    ];
    let cubes = [lms[0].powi(3), lms[1].powi(3), lms[2].powi(3)];
    let first = [
        3.0 * slopes[0] * lms[0].powi(2),
        3.0 * slopes[1] * lms[1].powi(2),
        3.0 * slopes[2] * lms[2].powi(2),
    ];
    let second = [
        6.0 * slopes[0].powi(2) * lms[0],
        6.0 * slopes[1].powi(2) * lms[1],
        6.0 * slopes[2].powi(2) * lms[2],
    ];
    let mut min_step = f64::MAX;
    for row in LMS_TO_LINEAR_SRGB {
        let f = dot3(row, cubes) - 1.0;
        let f1 = dot3(row, first);
        let f2 = dot3(row, second);
        let u = f1 / (f1 * f1 - 0.5 * f * f2);
        if u >= 0.0 {
            min_step = min_step.min(-f * u);
        }
    }
    t + min_step
}

fn chroma_stops(l: f64, a: f64, b: f64) -> (f64, f64, f64) {
    let peak = cusp(a, b);
    let c_max = max_chroma(a, b, l, peak);
    let denom = (l * (peak.1 / peak.0)).min((1.0 - l) * (peak.1 / (1.0 - peak.0)));
    let k = c_max / denom;
    let mid_s = 0.115_169_93
        + 1.0
            / (7.447_789_7
                + 4.159_012_4 * b
                + a * (-2.195_573_47
                    + 1.751_984_01 * b
                    + a * (-2.137_049_48 - 10.023_010_43 * b
                        + a * (-4.248_945_61 + 5.387_708_19 * b + 4.698_910_13 * a))));
    let mid_t = 0.112_396_42
        + 1.0
            / (1.613_203_2 - 0.681_243_79 * b
                + a * (0.403_706_12
                    + 0.901_481_23 * b
                    + a * (-0.270_879_43
                        + 0.612_239_9 * b
                        + a * (0.002_992_15 - 0.453_995_68 * b - 0.146_618_72 * a))));
    let c_mid = 0.9
        * k
        * (1.0 / (1.0 / (l * mid_s).powi(4) + 1.0 / ((1.0 - l) * mid_t).powi(4)))
            .sqrt()
            .sqrt();
    let c0 = (1.0 / (1.0 / (l * 0.4).powi(2) + 1.0 / ((1.0 - l) * 0.8).powi(2))).sqrt();
    (c0, c_mid, c_max)
}

pub(crate) fn okhsl_to_rgb(hue: f64, saturation: f64, lightness: f64) -> (u8, u8, u8) {
    let l = okhsl_to_oklab_lightness(lightness);
    let lab = if l > 0.0 && l < 1.0 && saturation > 0.0 {
        let angle = (2.0 * std::f64::consts::PI * (((hue % 360.0) + 360.0) % 360.0)) / 360.0;
        let a = angle.cos();
        let b = angle.sin();
        let (c0, c_mid, c_max) = chroma_stops(l, a, b);
        let chroma = if saturation < 0.8 {
            let t = 1.25 * saturation;
            let k1 = 0.8 * c0;
            (t * k1) / (1.0 - (1.0 - k1 / c_mid) * t)
        } else {
            let t = 5.0 * (saturation - 0.8);
            let k1 = (0.2 * c_mid.powi(2) * 1.25_f64.powi(2)) / c0;
            c_mid + (t * k1) / (1.0 - (1.0 - k1 / (c_max - c_mid)) * t)
        };
        [l, chroma * a, chroma * b]
    } else {
        [l, 0.0, 0.0]
    };
    linear_srgb_to_rgb(oklab_to_linear_srgb(lab))
}

fn is_in_srgb_gamut(linear: Vec3) -> bool {
    const EPS: f64 = 1e-7;
    linear.iter().all(|&c| (-EPS..=1.0 + EPS).contains(&c))
}

pub(crate) fn oklch_to_rgb(l: f64, c: f64, h: f64) -> (u8, u8, u8) {
    let radians = h.to_radians();
    let cos = radians.cos();
    let sin = radians.sin();
    let at_chroma = |chroma: f64| oklab_to_linear_srgb([l, chroma * cos, chroma * sin]);
    let direct = at_chroma(c);
    if is_in_srgb_gamut(direct) {
        return linear_srgb_to_rgb(direct);
    }
    let mut linear = at_chroma(0.0);
    let mut low = 0.0;
    let mut high = c;
    for _ in 0..20 {
        let mid = 0.5 * (low + high);
        let candidate = at_chroma(mid);
        if is_in_srgb_gamut(candidate) {
            low = mid;
            linear = candidate;
        } else {
            high = mid;
        }
    }
    linear_srgb_to_rgb(linear)
}

fn indexed_to_rgb(index: u8) -> (u8, u8, u8) {
    const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
    if index < 16 {
        return (128, 128, 128);
    }
    if index < 232 {
        let cube = usize::from(index - 16);
        return (CUBE[cube / 36], CUBE[(cube % 36) / 6], CUBE[cube % 6]);
    }
    let gray = 8 + (index - 232) * 10;
    (gray, gray, gray)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn okhsl_matches_legacy_pi_reference_vectors() {
        // Matches legacy/pi/packages/tui/test/colors.test.ts: okhsl(29.23 100% 56.8%) == rgb(255, 0, 0)
        assert_eq!(
            parse_color_str("okhsl(29.23 100% 56.8%)").unwrap(),
            Color::Rgb(255, 0, 0)
        );
        assert_eq!(
            parse_color_str("OKHSL(250deg 60% 55%)").unwrap(),
            parse_color_str("okhsl(250 0.6 0.55)").unwrap()
        );
        assert!(parse_color_str("okhsl(250 160% 55%)").is_err());
    }

    #[test]
    fn builtin_dark_and_light_themes_load_with_all_tokens() {
        let dark = Theme::builtin_dark();
        let light = Theme::builtin_light();
        assert_eq!(dark.appearance, TerminalAppearance::Dark);
        assert_eq!(light.appearance, TerminalAppearance::Light);
        assert!(dark.bg_color(BgToken::ToolPendingBg).is_some());
        assert!(dark.bg_color(BgToken::ToolSuccessBg).is_some());
        assert!(dark.bg_color(BgToken::ToolErrorBg).is_some());
        assert!(dark.fg_color(FgToken::ToolDiffAdded).is_some());
        assert!(dark.fg_color(FgToken::ToolDiffRemoved).is_some());
        assert!(dark.fg_color(FgToken::ThinkingMax).is_some());
    }

    #[test]
    fn custom_theme_resolves_vars_fallbacks_and_detects_cycles() {
        let mut base: Value = serde_json::from_str(BUILTIN_DARK_JSON).unwrap();
        {
            let obj = base.as_object_mut().unwrap();
            obj.insert("name".into(), Value::String("custom-test".into()));
            let colors = obj.get_mut("colors").unwrap().as_object_mut().unwrap();
            colors.remove("thinkingMax");
            colors.remove("searchMatchBg");
        }
        let parsed =
            Theme::from_json_str("custom-test", &base.to_string(), TerminalAppearance::Dark)
                .expect("optional tokens fall back cleanly");
        assert_eq!(
            parsed.fg_color(FgToken::ThinkingMax),
            parsed.fg_color(FgToken::ThinkingXhigh)
        );
        assert_eq!(
            parsed.bg_color(BgToken::SearchMatchBg),
            parsed.bg_color(BgToken::SelectedBg)
        );

        {
            let obj = base.as_object_mut().unwrap();
            let vars = obj.get_mut("vars").unwrap().as_object_mut().unwrap();
            vars.insert("loopA".into(), Value::String("loopB".into()));
            vars.insert("loopB".into(), Value::String("loopA".into()));
            obj.get_mut("colors")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("accent".into(), Value::String("loopA".into()));
        }
        assert!(
            Theme::from_json_str("broken", &base.to_string(), TerminalAppearance::Dark).is_err()
        );
    }

    #[test]
    fn auto_theme_pair_quantization_and_osc_parsers_match_legacy_pi() {
        assert_eq!(
            parse_auto_theme_setting("light/dark"),
            Some(("light", "dark"))
        );
        assert_eq!(parse_auto_theme_setting("single"), None);
        assert_eq!(parse_auto_theme_setting("a/b/c"), None);

        let dark_from_pair = Theme::resolve(
            Some("light/dark"),
            TerminalAppearance::Dark,
            None,
            None,
            false,
            &[],
        );
        let light_from_pair = Theme::resolve(
            Some("light/dark"),
            TerminalAppearance::Light,
            None,
            None,
            false,
            &[],
        );
        assert_eq!(dark_from_pair.name, "dark");
        assert_eq!(light_from_pair.name, "light");

        let quantized = dark_from_pair.quantized_256();
        assert!(matches!(
            quantized.fg_color(FgToken::Accent),
            Some(Color::Indexed(_))
        ));

        assert_eq!(
            super::super::terminal::parse_color_scheme_report("\x1b[?997;1n"),
            Some(TerminalAppearance::Dark)
        );
        assert_eq!(
            super::super::terminal::parse_color_scheme_report("\x1b[?997;2n"),
            Some(TerminalAppearance::Light)
        );
        assert_eq!(
            super::super::terminal::parse_osc_color_response("\x1b]11;rgb:1e1e/2020/2828\x07"),
            Some((
                super::super::terminal::OscColorTarget::Background,
                Some(super::super::terminal::RgbColor::new(30, 32, 40))
            ))
        );
        assert_eq!(
            super::super::terminal::parse_osc_color_response("\x1b]4;5;#f4b8e4\x1b\\"),
            Some((
                super::super::terminal::OscColorTarget::Palette(5),
                Some(super::super::terminal::RgbColor::new(244, 184, 228))
            ))
        );
    }
}
