//! Immutable per-generation configuration and persistence port for [`crate::TidyPlugin`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Outer chrome style drawn around tool and message surfaces when tidy mode is active.
///
/// Matches TS `Andy8647/pi-tidy`:
/// - `rail` (default): open top and bottom horizontal rules with no side walls.
/// - `frame`: rounded four-sided box (`╭─╮│╰─╯`) on a transparent background.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TidyStyle {
    #[default]
    Rail,
    Frame,
}

impl TidyStyle {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rail => "rail",
            Self::Frame => "frame",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "rail" | "rules" => Some(Self::Rail),
            "frame" | "rounded" | "box" => Some(Self::Frame),
            _ => None,
        }
    }
}

/// Surface-specific edge style override (`userMessageStyle` / `finalReplyStyle`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TidySurfaceStyle {
    /// Inherit `tidy.style`.
    #[default]
    FollowStyle,
    Rail,
    Frame,
    Off,
}

impl TidySurfaceStyle {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FollowStyle => "follow-style",
            Self::Rail => "rail",
            Self::Frame => "frame",
            Self::Off => "off",
        }
    }

    pub const fn resolve(self, base: TidyStyle) -> Option<TidyStyle> {
        match self {
            Self::FollowStyle => Some(base),
            Self::Rail => Some(TidyStyle::Rail),
            Self::Frame => Some(TidyStyle::Frame),
            Self::Off => None,
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "follow" | "follow-style" | "default" | "inherit" => Some(Self::FollowStyle),
            "rail" | "rules" => Some(Self::Rail),
            "frame" | "rounded" | "box" => Some(Self::Frame),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// Horizontal alignment of framed/railed user messages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TidyAlign {
    #[default]
    Left,
    Right,
}

impl TidyAlign {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            _ => None,
        }
    }
}

/// Maximum text width before wrapping for tidy user messages (`"auto"`, fraction `0 < f <= 1`, or columns).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TidyMaxWidth {
    #[default]
    Auto,
    /// Fraction of viewport width in parts-per-million (`1..=1_000_000`).
    FractionPpm(u32),
    /// Explicit column count (`> 1`).
    Columns(usize),
}

impl TidyMaxWidth {
    pub fn from_number(value: f64) -> Option<Self> {
        if !value.is_finite() || value <= 0.0 {
            return None;
        }
        if value <= 1.0 {
            let ppm = (value * 1_000_000.0).round() as u32;
            Some(Self::FractionPpm(ppm.clamp(1, 1_000_000)))
        } else {
            Some(Self::Columns((value.floor() as usize).max(1)))
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            return Some(Self::Auto);
        }
        trimmed.parse::<f64>().ok().and_then(Self::from_number)
    }

    pub fn display_value(self) -> String {
        match self {
            Self::Auto => "auto".to_string(),
            Self::FractionPpm(ppm) => {
                let pct = (f64::from(ppm) / 10_000.0).round();
                format!("{pct:.0}%")
            }
            Self::Columns(cols) => format!("{cols} cols"),
        }
    }

    pub fn text_width(self, total_width: usize) -> usize {
        let inside = total_width.saturating_sub(2).max(1);
        match self {
            Self::Auto => inside,
            Self::FractionPpm(ppm) => {
                let cols = ((total_width as f64) * (f64::from(ppm) / 1_000_000.0)).floor() as usize;
                cols.clamp(1, inside)
            }
            Self::Columns(cols) => cols.clamp(1, inside),
        }
    }

    pub fn to_json_value(self) -> serde_json::Value {
        match self {
            Self::Auto => serde_json::Value::String("auto".to_string()),
            Self::FractionPpm(ppm) => serde_json::json!(f64::from(ppm) / 1_000_000.0),
            Self::Columns(cols) => serde_json::json!(cols),
        }
    }
}

/// Whole-turn folding mode (`tidy.collapseTurns`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TidyCollapseTurns {
    #[default]
    AfterRun,
    Live,
    Off,
}

impl TidyCollapseTurns {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AfterRun => "afterRun",
            Self::Live => "live",
            Self::Off => "off",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "afterRun" | "after-run" | "afterrun" => Some(Self::AfterRun),
            "live" => Some(Self::Live),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// Message top-edge header layout (`inline` vs `split`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TidyHeaderStyle {
    #[default]
    Inline,
    Split,
}

impl TidyHeaderStyle {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Split => "split",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "inline" => Some(Self::Inline),
            "split" => Some(Self::Split),
            _ => None,
        }
    }
}

/// Per-message-kind border colors (`tidy.messageBorderColors`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TidyMessageBorderColors {
    pub assistant: String,
    pub user: String,
    pub compaction: String,
    pub branch: String,
    pub custom: String,
}

impl Default for TidyMessageBorderColors {
    fn default() -> Self {
        Self {
            assistant: "border".to_string(),
            user: "border".to_string(),
            compaction: "customMessageLabel".to_string(),
            branch: "mdCode".to_string(),
            custom: "warning".to_string(),
        }
    }
}

/// Default per-tool border & label colors matching TS `pi-tidy`.
pub fn default_tool_colors() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("bash".to_string(), "bashMode".to_string()),
        ("powershell".to_string(), "bashMode".to_string()),
        ("read".to_string(), "toolTitle".to_string()),
        ("edit".to_string(), "syntaxVariable".to_string()),
        ("hashline_edit".to_string(), "syntaxVariable".to_string()),
        ("write".to_string(), "syntaxVariable".to_string()),
        ("grep".to_string(), "syntaxOperator".to_string()),
        ("find".to_string(), "syntaxOperator".to_string()),
        ("ls".to_string(), "syntaxOperator".to_string()),
        ("mcp".to_string(), "customMessageLabel".to_string()),
    ])
}

/// Generation-local configuration consumed by tidy presenters and `/tidy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TidyConfig {
    pub enabled: bool,
    pub style: TidyStyle,
    pub icons: bool,
    pub user_message_style: TidySurfaceStyle,
    pub user_message_align: TidyAlign,
    pub user_message_max_width: TidyMaxWidth,
    pub user_message_fill: bool,
    pub user_message_time: bool,
    pub collapse_turns: TidyCollapseTurns,
    pub final_reply_style: TidySurfaceStyle,
    pub message_time_format: String,
    pub message_header_style: TidyHeaderStyle,
    pub reply_metrics: bool,
    pub frame_messages: bool,
    pub message_border_colors: TidyMessageBorderColors,
    pub group_tools: bool,
    pub group_open: bool,
    pub tool_row_lines: u8,
    pub always_show_tools: Vec<String>,
    pub highlight_bash: bool,
    pub bash_result_lines: usize,
    pub write_lines: usize,
    pub split_diff: bool,
    pub split_diff_min_width: usize,
    pub diff_lines: usize,
    pub diff_context: usize,
    pub code_blocks: bool,
    pub render_markdown: bool,
    pub render_latex: bool,
    pub tool_colors: BTreeMap<String, String>,
    pub thinking_color: String,
    pub hex_swatches: bool,
    pub background_jobs: bool,
    pub hide_job_notifications: bool,
    pub dedupe_errors: bool,
    pub clean_copy: bool,
    pub show_duration: bool,
}

impl Default for TidyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            style: TidyStyle::Rail,
            icons: true,
            user_message_style: TidySurfaceStyle::FollowStyle,
            user_message_align: TidyAlign::Left,
            user_message_max_width: TidyMaxWidth::Auto,
            user_message_fill: false,
            user_message_time: true,
            collapse_turns: TidyCollapseTurns::AfterRun,
            final_reply_style: TidySurfaceStyle::FollowStyle,
            message_time_format: "auto".to_string(),
            message_header_style: TidyHeaderStyle::Inline,
            reply_metrics: false,
            frame_messages: true,
            message_border_colors: TidyMessageBorderColors::default(),
            group_tools: true,
            group_open: false,
            tool_row_lines: 1,
            always_show_tools: vec![
                "edit".to_string(),
                "hashline_edit".to_string(),
                "write".to_string(),
            ],
            highlight_bash: true,
            bash_result_lines: 1,
            write_lines: 10,
            split_diff: true,
            split_diff_min_width: 72,
            diff_lines: 20,
            diff_context: 4,
            code_blocks: true,
            render_markdown: true,
            render_latex: true,
            tool_colors: default_tool_colors(),
            thinking_color: "warning".to_string(),
            hex_swatches: true,
            background_jobs: true,
            hide_job_notifications: true,
            dedupe_errors: true,
            clean_copy: true,
            show_duration: true,
        }
    }
}

/// Sparse configuration edit emitted by `/tidy` commands and interactive settings UI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TidyConfigPatch {
    pub enabled: Option<bool>,
    pub style: Option<TidyStyle>,
    pub icons: Option<bool>,
    pub user_message_style: Option<TidySurfaceStyle>,
    pub user_message_align: Option<TidyAlign>,
    pub user_message_max_width: Option<TidyMaxWidth>,
    pub user_message_fill: Option<bool>,
    pub user_message_time: Option<bool>,
    pub collapse_turns: Option<TidyCollapseTurns>,
    pub final_reply_style: Option<TidySurfaceStyle>,
    pub message_time_format: Option<String>,
    pub message_header_style: Option<TidyHeaderStyle>,
    pub reply_metrics: Option<bool>,
    pub frame_messages: Option<bool>,
    pub message_border_colors: Option<TidyMessageBorderColors>,
    pub group_tools: Option<bool>,
    pub group_open: Option<bool>,
    pub tool_row_lines: Option<u8>,
    pub always_show_tools: Option<Vec<String>>,
    pub highlight_bash: Option<bool>,
    pub bash_result_lines: Option<usize>,
    pub write_lines: Option<usize>,
    pub split_diff: Option<bool>,
    pub split_diff_min_width: Option<usize>,
    pub diff_lines: Option<usize>,
    pub diff_context: Option<usize>,
    pub code_blocks: Option<bool>,
    pub render_markdown: Option<bool>,
    pub render_latex: Option<bool>,
    pub tool_colors: Option<BTreeMap<String, String>>,
    pub thinking_color: Option<String>,
    pub hex_swatches: Option<bool>,
    pub background_jobs: Option<bool>,
    pub hide_job_notifications: Option<bool>,
    pub dedupe_errors: Option<bool>,
    pub clean_copy: Option<bool>,
    pub show_duration: Option<bool>,
}

impl TidyConfigPatch {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// Encodes only modified fields as a sparse JSON merge patch for the `"tidy"` namespace.
    ///
    /// [`TidySurfaceStyle::FollowStyle`] emits `Value::Null` so `PluginSettingsStore::patch_namespace`
    /// deletes the explicit override and falls back to `tidy.style`.
    pub fn to_json_patch(&self) -> serde_json::Value {
        use serde_json::{Map, Value};
        let mut obj = Map::new();
        if let Some(v) = self.enabled {
            obj.insert("enabled".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.style {
            obj.insert("style".to_string(), Value::String(v.as_str().to_string()));
        }
        if let Some(v) = self.icons {
            obj.insert("icons".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.user_message_style {
            obj.insert(
                "userMessageStyle".to_string(),
                match v {
                    TidySurfaceStyle::FollowStyle => Value::Null,
                    other => Value::String(other.as_str().to_string()),
                },
            );
        }
        if let Some(v) = self.user_message_align {
            obj.insert(
                "userMessageAlign".to_string(),
                Value::String(v.as_str().to_string()),
            );
        }
        if let Some(v) = self.user_message_max_width {
            obj.insert("userMessageMaxWidth".to_string(), v.to_json_value());
        }
        if let Some(v) = self.user_message_fill {
            obj.insert("userMessageFill".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.user_message_time {
            obj.insert("userMessageTime".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.collapse_turns {
            obj.insert(
                "collapseTurns".to_string(),
                Value::String(v.as_str().to_string()),
            );
        }
        if let Some(v) = self.final_reply_style {
            obj.insert(
                "finalReplyStyle".to_string(),
                match v {
                    TidySurfaceStyle::FollowStyle => Value::Null,
                    other => Value::String(other.as_str().to_string()),
                },
            );
        }
        if let Some(ref v) = self.message_time_format {
            obj.insert("messageTimeFormat".to_string(), Value::String(v.clone()));
        }
        if let Some(v) = self.message_header_style {
            obj.insert(
                "messageHeaderStyle".to_string(),
                Value::String(v.as_str().to_string()),
            );
        }
        if let Some(v) = self.reply_metrics {
            obj.insert("replyMetrics".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.frame_messages {
            obj.insert("frameMessages".to_string(), Value::Bool(v));
        }
        if let Some(ref v) = self.message_border_colors
            && let Ok(val) = serde_json::to_value(v)
        {
            obj.insert("messageBorderColors".to_string(), val);
        }
        if let Some(v) = self.group_tools {
            obj.insert("groupTools".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.group_open {
            obj.insert("groupOpen".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.tool_row_lines {
            obj.insert("toolRowLines".to_string(), serde_json::json!(v));
        }
        if let Some(ref v) = self.always_show_tools {
            obj.insert("alwaysShowTools".to_string(), serde_json::json!(v));
        }
        if let Some(v) = self.highlight_bash {
            obj.insert("highlightBash".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.bash_result_lines {
            obj.insert("bashResultLines".to_string(), serde_json::json!(v));
        }
        if let Some(v) = self.write_lines {
            obj.insert("writeLines".to_string(), serde_json::json!(v));
        }
        if let Some(v) = self.split_diff {
            obj.insert("splitDiff".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.split_diff_min_width {
            obj.insert("splitDiffMinWidth".to_string(), serde_json::json!(v));
        }
        if let Some(v) = self.diff_lines {
            obj.insert("diffLines".to_string(), serde_json::json!(v));
        }
        if let Some(v) = self.diff_context {
            obj.insert("diffContext".to_string(), serde_json::json!(v.min(4)));
        }
        if let Some(v) = self.code_blocks {
            obj.insert("codeBlocks".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.render_markdown {
            obj.insert("renderMarkdown".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.render_latex {
            obj.insert("renderLatex".to_string(), Value::Bool(v));
        }
        if let Some(ref v) = self.tool_colors {
            obj.insert("toolColors".to_string(), serde_json::json!(v));
        }
        if let Some(ref v) = self.thinking_color {
            obj.insert("thinkingColor".to_string(), Value::String(v.clone()));
        }
        if let Some(v) = self.hex_swatches {
            obj.insert("hexSwatches".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.background_jobs {
            obj.insert("backgroundJobs".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.hide_job_notifications {
            obj.insert("hideJobNotifications".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.dedupe_errors {
            obj.insert("dedupeErrors".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.clean_copy {
            obj.insert("cleanCopy".to_string(), Value::Bool(v));
        }
        if let Some(v) = self.show_duration {
            obj.insert("showDuration".to_string(), Value::Bool(v));
        }
        Value::Object(obj)
    }
}

impl TidyConfig {
    /// Decodes the `"tidy"` namespace JSON value from [`pi_plugin::PluginSettingsStore`].
    ///
    /// When the namespace is absent (or `enabled` is unset), `enabled` defaults to `false` so
    /// stock Pi presentation remains the clean default until opted in via `tidy.enabled = true`
    /// or `/tidy on`.
    pub fn from_settings(namespace: Option<&serde_json::Value>) -> Self {
        let mut cfg = Self {
            enabled: false,
            ..Self::default()
        };
        let Some(object) = namespace.and_then(serde_json::Value::as_object) else {
            return cfg;
        };
        let get_bool = |k: &str| object.get(k).and_then(serde_json::Value::as_bool);
        let get_str = |k: &str| object.get(k).and_then(serde_json::Value::as_str);
        let get_u64 = |k: &str| object.get(k).and_then(serde_json::Value::as_u64);

        if let Some(v) = get_bool("enabled") {
            cfg.enabled = v;
        }
        if let Some(v) = get_str("style").and_then(TidyStyle::parse) {
            cfg.style = v;
        }
        if let Some(v) = get_bool("icons") {
            cfg.icons = v;
        }
        if let Some(v) = get_str("userMessageStyle").and_then(TidySurfaceStyle::parse) {
            cfg.user_message_style = v;
        }
        if let Some(v) = get_str("userMessageAlign").and_then(TidyAlign::parse) {
            cfg.user_message_align = v;
        }
        if let Some(raw) = object.get("userMessageMaxWidth") {
            if let Some(s) = raw.as_str() {
                if let Some(parsed) = TidyMaxWidth::parse(s) {
                    cfg.user_message_max_width = parsed;
                }
            } else if let Some(n) = raw.as_f64()
                && let Some(parsed) = TidyMaxWidth::from_number(n)
            {
                cfg.user_message_max_width = parsed;
            }
        }
        if let Some(v) = get_bool("userMessageFill") {
            cfg.user_message_fill = v;
        }
        if let Some(v) = get_bool("userMessageTime") {
            cfg.user_message_time = v;
        }
        if let Some(v) = get_str("collapseTurns").and_then(TidyCollapseTurns::parse) {
            cfg.collapse_turns = v;
        }
        if let Some(v) = get_str("finalReplyStyle").and_then(TidySurfaceStyle::parse) {
            cfg.final_reply_style = v;
        } else if let Some(framed) = get_bool("frameFinalReply") {
            cfg.final_reply_style = if framed {
                TidySurfaceStyle::Frame
            } else {
                TidySurfaceStyle::Off
            };
        }
        if let Some(v) = get_str("messageTimeFormat").filter(|s| !s.trim().is_empty()) {
            cfg.message_time_format = v.to_string();
        }
        if let Some(v) = get_str("messageHeaderStyle").and_then(TidyHeaderStyle::parse) {
            cfg.message_header_style = v;
        }
        if let Some(v) = get_bool("replyMetrics") {
            cfg.reply_metrics = v;
        }
        if let Some(v) = get_bool("frameMessages") {
            cfg.frame_messages = v;
        }
        if let Some(map) = object
            .get("messageBorderColors")
            .and_then(serde_json::Value::as_object)
        {
            if let Some(v) = map.get("assistant").and_then(serde_json::Value::as_str) {
                cfg.message_border_colors.assistant = v.to_string();
            }
            if let Some(v) = map.get("user").and_then(serde_json::Value::as_str) {
                cfg.message_border_colors.user = v.to_string();
            }
            if let Some(v) = map.get("compaction").and_then(serde_json::Value::as_str) {
                cfg.message_border_colors.compaction = v.to_string();
            }
            if let Some(v) = map.get("branch").and_then(serde_json::Value::as_str) {
                cfg.message_border_colors.branch = v.to_string();
            }
            if let Some(v) = map.get("custom").and_then(serde_json::Value::as_str) {
                cfg.message_border_colors.custom = v.to_string();
            }
        }
        if let Some(v) = get_bool("groupTools") {
            cfg.group_tools = v;
        }
        if let Some(v) = get_bool("groupOpen") {
            cfg.group_open = v;
        }
        if let Some(v) = get_u64("toolRowLines") {
            cfg.tool_row_lines = if v == 2 { 2 } else { 1 };
        }
        if let Some(arr) = object
            .get("alwaysShowTools")
            .and_then(serde_json::Value::as_array)
        {
            cfg.always_show_tools = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
        }
        if let Some(v) = get_bool("highlightBash") {
            cfg.highlight_bash = v;
        }
        if let Some(v) = get_u64("bashResultLines") {
            cfg.bash_result_lines = usize::try_from(v).unwrap_or(usize::MAX).clamp(0, 50);
        }
        if let Some(v) = get_u64("writeLines").or_else(|| get_u64("writePreviewLines")) {
            cfg.write_lines = usize::try_from(v).unwrap_or(usize::MAX).clamp(0, 50);
        }
        if let Some(v) = get_bool("splitDiff") {
            cfg.split_diff = v;
        }
        if let Some(v) = get_u64("splitDiffMinWidth") {
            cfg.split_diff_min_width = usize::try_from(v).unwrap_or(usize::MAX).clamp(20, 400);
        }
        if let Some(v) = get_u64("diffLines") {
            cfg.diff_lines = usize::try_from(v).unwrap_or(usize::MAX).clamp(0, 200);
        }
        if let Some(v) = get_u64("diffContext") {
            cfg.diff_context = usize::try_from(v).unwrap_or(4).min(4);
        }
        if let Some(v) = get_bool("codeBlocks") {
            cfg.code_blocks = v;
        }
        if let Some(v) = get_bool("renderMarkdown").or_else(|| get_bool("renderMarkdownRead")) {
            cfg.render_markdown = v;
        }
        if let Some(v) = get_bool("renderLatex") {
            cfg.render_latex = v;
        }
        if let Some(map) = object
            .get("toolColors")
            .and_then(serde_json::Value::as_object)
        {
            let mut parsed = BTreeMap::new();
            for (tool, color) in map {
                if let Some(s) = color.as_str() {
                    parsed.insert(tool.clone(), s.to_string());
                }
            }
            cfg.tool_colors = parsed;
        }
        if let Some(v) = get_str("thinkingColor").filter(|s| !s.trim().is_empty()) {
            cfg.thinking_color = v.to_string();
        }
        if let Some(v) = get_bool("hexSwatches") {
            cfg.hex_swatches = v;
        }
        if let Some(v) = get_bool("backgroundJobs") {
            cfg.background_jobs = v;
        }
        if let Some(v) = get_bool("hideJobNotifications") {
            cfg.hide_job_notifications = v;
        }
        if let Some(v) = get_bool("dedupeErrors") {
            cfg.dedupe_errors = v;
        }
        if let Some(v) = get_bool("cleanCopy") {
            cfg.clean_copy = v;
        }
        if let Some(v) = get_bool("showDuration") {
            cfg.show_duration = v;
        }
        cfg
    }

    pub fn apply_patch(&mut self, patch: &TidyConfigPatch) {
        if let Some(v) = patch.enabled {
            self.enabled = v;
        }
        if let Some(v) = patch.style {
            self.style = v;
        }
        if let Some(v) = patch.icons {
            self.icons = v;
        }
        if let Some(v) = patch.user_message_style {
            self.user_message_style = v;
        }
        if let Some(v) = patch.user_message_align {
            self.user_message_align = v;
        }
        if let Some(v) = patch.user_message_max_width {
            self.user_message_max_width = v;
        }
        if let Some(v) = patch.user_message_fill {
            self.user_message_fill = v;
        }
        if let Some(v) = patch.user_message_time {
            self.user_message_time = v;
        }
        if let Some(v) = patch.collapse_turns {
            self.collapse_turns = v;
        }
        if let Some(v) = patch.final_reply_style {
            self.final_reply_style = v;
        }
        if let Some(ref v) = patch.message_time_format {
            self.message_time_format = v.clone();
        }
        if let Some(v) = patch.message_header_style {
            self.message_header_style = v;
        }
        if let Some(v) = patch.reply_metrics {
            self.reply_metrics = v;
        }
        if let Some(v) = patch.frame_messages {
            self.frame_messages = v;
        }
        if let Some(ref v) = patch.message_border_colors {
            self.message_border_colors = v.clone();
        }
        if let Some(v) = patch.group_tools {
            self.group_tools = v;
        }
        if let Some(v) = patch.group_open {
            self.group_open = v;
        }
        if let Some(v) = patch.tool_row_lines {
            self.tool_row_lines = v;
        }
        if let Some(ref v) = patch.always_show_tools {
            self.always_show_tools = v.clone();
        }
        if let Some(v) = patch.highlight_bash {
            self.highlight_bash = v;
        }
        if let Some(v) = patch.bash_result_lines {
            self.bash_result_lines = v;
        }
        if let Some(v) = patch.write_lines {
            self.write_lines = v;
        }
        if let Some(v) = patch.split_diff {
            self.split_diff = v;
        }
        if let Some(v) = patch.split_diff_min_width {
            self.split_diff_min_width = v;
        }
        if let Some(v) = patch.diff_lines {
            self.diff_lines = v;
        }
        if let Some(v) = patch.diff_context {
            self.diff_context = v.min(4);
        }
        if let Some(v) = patch.code_blocks {
            self.code_blocks = v;
        }
        if let Some(v) = patch.render_markdown {
            self.render_markdown = v;
        }
        if let Some(v) = patch.render_latex {
            self.render_latex = v;
        }
        if let Some(ref v) = patch.tool_colors {
            self.tool_colors = v.clone();
        }
        if let Some(ref v) = patch.thinking_color {
            self.thinking_color = v.clone();
        }
        if let Some(v) = patch.hex_swatches {
            self.hex_swatches = v;
        }
        if let Some(v) = patch.background_jobs {
            self.background_jobs = v;
        }
        if let Some(v) = patch.hide_job_notifications {
            self.hide_job_notifications = v;
        }
        if let Some(v) = patch.dedupe_errors {
            self.dedupe_errors = v;
        }
        if let Some(v) = patch.clean_copy {
            self.clean_copy = v;
        }
        if let Some(v) = patch.show_duration {
            self.show_duration = v;
        }
    }
}
