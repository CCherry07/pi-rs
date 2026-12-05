use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{CompactionSettingError, CompactionTokenSettings};

/// One settings document's product scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsScope {
    Global,
    Project,
    Workspace,
}

/// Declarative inline `settings` overlay from an active entry in `<agent_dir>/workspaces.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSettingsOverlay {
    pub path: PathBuf,
    pub settings: Map<String, Value>,
}

impl WorkspaceSettingsOverlay {
    pub fn new(path: impl Into<PathBuf>, settings: Map<String, Value>) -> Self {
        Self {
            path: path.into(),
            settings,
        }
    }
}

/// The cwd, trust decision, and optional workspace-preset overlay used to build one immutable settings snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsContext {
    pub cwd: PathBuf,
    pub project_trusted: bool,
    pub workspace_overlay: Option<WorkspaceSettingsOverlay>,
}

impl SettingsContext {
    pub fn new(cwd: impl Into<PathBuf>, project_trusted: bool) -> Self {
        Self {
            cwd: cwd.into(),
            project_trusted,
            workspace_overlay: None,
        }
    }

    pub fn with_workspace_overlay(
        mut self,
        path: impl Into<PathBuf>,
        settings: Map<String, Value>,
    ) -> Self {
        self.workspace_overlay = Some(WorkspaceSettingsOverlay::new(path, settings));
        self
    }

    pub fn with_optional_workspace_overlay(
        mut self,
        overlay: Option<WorkspaceSettingsOverlay>,
    ) -> Self {
        self.workspace_overlay = overlay;
        self
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DefaultProjectTrust {
    #[default]
    Ask,
    Always,
    Never,
}

impl DefaultProjectTrust {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    pub(crate) fn parse_setting(value: &str) -> Option<Self> {
        match value {
            "ask" => Some(Self::Ask),
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueueModeSetting {
    All,
    #[default]
    OneAtATime,
}

impl QueueModeSetting {
    pub(crate) fn parse_setting(value: &str) -> Option<Self> {
        match value {
            "all" => Some(Self::All),
            "one-at-a-time" => Some(Self::OneAtATime),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TransportSetting {
    Sse,
    Websocket,
    WebsocketCached,
    #[default]
    Auto,
}

impl TransportSetting {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Sse => "sse",
            Self::Websocket => "websocket",
            Self::WebsocketCached => "websocket-cached",
            Self::Auto => "auto",
        }
    }

    pub(crate) fn parse_setting(value: &str) -> Option<Self> {
        match value {
            "sse" => Some(Self::Sse),
            "websocket" => Some(Self::Websocket),
            "websocket-cached" => Some(Self::WebsocketCached),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevelSetting {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ThinkingLevelSetting {
    pub(crate) fn parse_setting(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionSettings {
    pub enabled: bool,
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
}

impl Default for CompactionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            reserve_tokens: 16_384,
            keep_recent_tokens: 20_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BranchSummarySettings {
    pub reserve_tokens: u64,
    pub skip_prompt: bool,
}

impl Default for BranchSummarySettings {
    fn default() -> Self {
        Self {
            reserve_tokens: 16_384,
            skip_prompt: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderRetrySettings {
    pub timeout_ms: Option<u64>,
    pub max_retries: Option<u32>,
    pub max_retry_delay_ms: u64,
}

impl Default for ProviderRetrySettings {
    fn default() -> Self {
        Self {
            timeout_ms: None,
            max_retries: None,
            max_retry_delay_ms: 60_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetrySettings {
    pub enabled: bool,
    pub max_retries: u32,
    pub base_delay_ms: u64,
    pub provider: ProviderRetrySettings,
}

impl Default for RetrySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 2_000,
            provider: ProviderRetrySettings::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageSettings {
    pub auto_resize: bool,
    pub block_images: bool,
}

impl Default for ImageSettings {
    fn default() -> Self {
        Self {
            auto_resize: true,
            block_images: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TuiModeSetting {
    #[default]
    Fullscreen,
    Regular,
}

impl TuiModeSetting {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fullscreen => "fullscreen",
            Self::Regular => "regular",
        }
    }

    pub(crate) fn parse_setting(value: &str) -> Option<Self> {
        match value {
            "fullscreen" => Some(Self::Fullscreen),
            "regular" => Some(Self::Regular),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FullscreenExitOutputSetting {
    #[default]
    Transcript,
    ResumeHint,
}

impl FullscreenExitOutputSetting {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Transcript => "transcript",
            Self::ResumeHint => "resume-hint",
        }
    }

    pub(crate) fn parse_setting(value: &str) -> Option<Self> {
        match value {
            "transcript" => Some(Self::Transcript),
            "resume-hint" => Some(Self::ResumeHint),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FullscreenScrollbarSetting {
    #[default]
    Auto,
    Always,
    Hidden,
}

impl FullscreenScrollbarSetting {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Hidden => "hidden",
        }
    }

    pub(crate) fn parse_setting(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "always" => Some(Self::Always),
            "hidden" => Some(Self::Hidden),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum QuietStartupSetting {
    #[default]
    Off,
    Header,
    All,
}

impl QuietStartupSetting {
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Header => "header",
            Self::All => "all",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MermaidModeSetting {
    Off,
    Final,
    #[default]
    Streaming,
}

impl MermaidModeSetting {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Final => "final",
            Self::Streaming => "streaming",
        }
    }

    pub(crate) fn parse_setting(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "final" => Some(Self::Final),
            "streaming" => Some(Self::Streaming),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TreeFilterModeSetting {
    #[default]
    Default,
    NoTools,
    UserOnly,
    LabeledOnly,
    All,
}

impl TreeFilterModeSetting {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::NoTools => "no-tools",
            Self::UserOnly => "user-only",
            Self::LabeledOnly => "labeled-only",
            Self::All => "all",
        }
    }

    pub(crate) fn parse_setting(value: &str) -> Option<Self> {
        match value {
            "default" => Some(Self::Default),
            "no-tools" => Some(Self::NoTools),
            "user-only" => Some(Self::UserOnly),
            "labeled-only" => Some(Self::LabeledOnly),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DoubleEscapeActionSetting {
    #[default]
    Tree,
    Fork,
    None,
}

impl DoubleEscapeActionSetting {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tree => "tree",
            Self::Fork => "fork",
            Self::None => "none",
        }
    }

    pub(crate) fn parse_setting(value: &str) -> Option<Self> {
        match value {
            "tree" => Some(Self::Tree),
            "fork" => Some(Self::Fork),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PresentationDensitySetting {
    #[default]
    Comfortable,
    Compact,
}

impl PresentationDensitySetting {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Comfortable => "comfortable",
            Self::Compact => "compact",
        }
    }

    pub(crate) fn parse_setting(value: &str) -> Option<Self> {
        match value {
            "comfortable" => Some(Self::Comfortable),
            "compact" => Some(Self::Compact),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PresentationIconSetSetting {
    #[default]
    Unicode,
    Ascii,
}

impl PresentationIconSetSetting {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unicode => "unicode",
            Self::Ascii => "ascii",
        }
    }

    pub(crate) fn parse_setting(value: &str) -> Option<Self> {
        match value {
            "unicode" => Some(Self::Unicode),
            "ascii" => Some(Self::Ascii),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownSettings {
    pub code_block_indent: String,
    pub mermaid: MermaidModeSetting,
}

impl Default for MarkdownSettings {
    fn default() -> Self {
        Self {
            code_block_indent: "  ".to_string(),
            mermaid: MermaidModeSetting::Streaming,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSettings {
    pub show_images: bool,
    pub image_width_cells: u16,
}

impl Default for TerminalSettings {
    fn default() -> Self {
        Self {
            show_images: true,
            image_width_cells: 60,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThinkingBudgetsSettings {
    pub minimal: Option<u64>,
    pub low: Option<u64>,
    pub medium: Option<u64>,
    pub high: Option<u64>,
}

/// Current Pi package source syntax. Resource filters not consumed by the
/// current frontend are retained for non-UI resource resolution and round trips.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PackageSource {
    String(String),
    Filter(PackageFilter),
}

impl PackageSource {
    pub fn source(&self) -> &str {
        match self {
            Self::String(source) => source,
            Self::Filter(filter) => &filter.source,
        }
    }

    pub fn filter(&self) -> Option<&PackageFilter> {
        match self {
            Self::String(_) => None,
            Self::Filter(filter) => Some(filter),
        }
    }

    pub fn set_source(&mut self, source: String) {
        match self {
            Self::String(existing) => *existing = source,
            Self::Filter(filter) => filter.source = source,
        }
    }

    pub fn is_autoload_delta(&self) -> bool {
        matches!(self, Self::Filter(filter) if filter.autoload == Some(false))
    }

    pub fn may_enable_extensions(&self) -> bool {
        match self {
            Self::String(_) => true,
            Self::Filter(filter) => filter.extensions.as_ref().map_or_else(
                || filter.autoload != Some(false),
                |extensions| !extensions.is_empty(),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageFilter {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autoload: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompts: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub themes: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// First-party feature selections from settings; the product host may further restrict them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureSettings {
    pub hashline: bool,
    pub memory: bool,
    pub subagents: bool,
    pub schedule: bool,
    pub skills: bool,
    pub prompt_templates: bool,
    pub session_transfer: bool,
    pub tidy: bool,
}

impl Default for FeatureSettings {
    fn default() -> Self {
        Self {
            hashline: false,
            memory: false,
            subagents: false,
            schedule: false,
            skills: true,
            prompt_templates: true,
            session_transfer: true,
            tidy: false,
        }
    }
}

/// Only edited feature flags are written; omitted fields retain their value or inheritance.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureSettingsPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hashline: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagents: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_templates: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_transfer: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tidy: Option<bool>,
}

/// Visual chrome style for the built-in tidy presentation plugin.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TidyStyleSetting {
    #[default]
    Rounded,
    Rail,
}

impl TidyStyleSetting {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rounded => "rounded",
            Self::Rail => "rail",
        }
    }

    pub(crate) fn parse_setting(value: &str) -> Option<Self> {
        match value {
            "rounded" => Some(Self::Rounded),
            "rail" => Some(Self::Rail),
            _ => None,
        }
    }
}

/// Configuration for the built-in tidy presentation plugin (`settings.json` -> `"tidy"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TidySettings {
    pub style: TidyStyleSetting,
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

impl Default for TidySettings {
    fn default() -> Self {
        Self {
            style: TidyStyleSetting::Rounded,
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

/// Sparse patch written to `"tidy"` in `settings.json`; omitted fields stay untouched.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TidySettingsPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<TidyStyleSetting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icons: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_tools: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub always_show_tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub highlight_bash: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bash_result_lines: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_preview_lines: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub render_markdown_read: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_duration: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_messages: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clean_copy: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CodemodeModeSetting {
    #[default]
    On,
    Only,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodemodeSettings {
    pub mode: CodemodeModeSetting,
    pub inline_budget: usize,
}

impl Default for CodemodeSettings {
    fn default() -> Self {
        Self {
            mode: CodemodeModeSetting::On,
            inline_budget: 3000,
        }
    }
}

/// Validated values from one raw document or the effective deep merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsValues {
    pub codemode: CodemodeSettings,
    pub features: FeatureSettings,
    pub tidy: TidySettings,
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub default_thinking_level: Option<ThinkingLevelSetting>,
    pub model_thinking_levels: BTreeMap<String, ThinkingLevelSetting>,
    pub transport: TransportSetting,
    pub steering_mode: QueueModeSetting,
    pub follow_up_mode: QueueModeSetting,
    pub compaction: CompactionSettings,
    /// Generation-local token policy with lazy validation of exact model entries.
    pub compaction_tokens: CompactionTokenSettings,
    pub branch_summary: BranchSummarySettings,
    pub retry: RetrySettings,
    pub default_project_trust: DefaultProjectTrust,
    pub shell_path: Option<String>,
    pub shell_command_prefix: Option<String>,
    pub npm_command: Option<Vec<String>>,
    pub packages: Vec<PackageSource>,
    pub extensions: Vec<String>,
    pub skills: Vec<String>,
    pub prompts: Vec<String>,
    pub themes: Vec<String>,
    pub theme: Option<String>,
    pub hide_thinking_block: bool,
    pub external_editor: Option<String>,
    pub output_pad: u8,
    pub presentation_density: PresentationDensitySetting,
    pub presentation_icon_set: PresentationIconSetSetting,
    pub editor_padding_x: u8,
    pub autocomplete_max_visible: u8,
    pub quiet_startup: QuietStartupSetting,
    pub show_hardware_cursor: Option<bool>,
    pub tui_mode: TuiModeSetting,
    pub fullscreen_exit_output: FullscreenExitOutputSetting,
    pub fullscreen_scrollbar: FullscreenScrollbarSetting,
    pub fullscreen_copy_on_select: bool,
    pub tree_filter_mode: TreeFilterModeSetting,
    pub double_escape_action: DoubleEscapeActionSetting,
    pub markdown: MarkdownSettings,
    pub terminal: TerminalSettings,
    pub enable_skill_commands: bool,
    pub enabled_models: Option<Vec<String>>,
    pub default_tools: Option<Vec<String>>,
    pub thinking_budgets: Option<ThinkingBudgetsSettings>,
    pub session_dir: Option<String>,
    pub http_proxy: Option<String>,
    pub http_idle_timeout_ms: u64,
    pub websocket_connect_timeout_ms: Option<u64>,
    pub images: ImageSettings,
}

impl Default for SettingsValues {
    fn default() -> Self {
        Self {
            features: FeatureSettings::default(),
            codemode: CodemodeSettings::default(),
            tidy: TidySettings::default(),
            default_provider: None,
            default_model: None,
            default_thinking_level: None,
            model_thinking_levels: BTreeMap::new(),
            transport: TransportSetting::Auto,
            steering_mode: QueueModeSetting::OneAtATime,
            follow_up_mode: QueueModeSetting::OneAtATime,
            compaction: CompactionSettings::default(),
            compaction_tokens: CompactionTokenSettings::default(),
            branch_summary: BranchSummarySettings::default(),
            retry: RetrySettings::default(),
            default_project_trust: DefaultProjectTrust::Ask,
            shell_path: None,
            shell_command_prefix: None,
            npm_command: None,
            packages: Vec::new(),
            extensions: Vec::new(),
            skills: Vec::new(),
            prompts: Vec::new(),
            themes: Vec::new(),
            theme: None,
            hide_thinking_block: false,
            external_editor: None,
            output_pad: 1,
            presentation_density: PresentationDensitySetting::Comfortable,
            presentation_icon_set: PresentationIconSetSetting::Unicode,
            editor_padding_x: 0,
            autocomplete_max_visible: 5,
            quiet_startup: QuietStartupSetting::Off,
            show_hardware_cursor: None,
            tui_mode: TuiModeSetting::Fullscreen,
            fullscreen_exit_output: FullscreenExitOutputSetting::Transcript,
            fullscreen_scrollbar: FullscreenScrollbarSetting::Auto,
            fullscreen_copy_on_select: true,
            tree_filter_mode: TreeFilterModeSetting::Default,
            double_escape_action: DoubleEscapeActionSetting::Tree,
            markdown: MarkdownSettings::default(),
            terminal: TerminalSettings::default(),
            enable_skill_commands: true,
            enabled_models: None,
            default_tools: None,
            thinking_budgets: None,
            session_dir: None,
            http_proxy: None,
            http_idle_timeout_ms: 300_000,
            websocket_connect_timeout_ms: None,
            images: ImageSettings::default(),
        }
    }
}

impl SettingsValues {
    /// Resolve token fields for an exact provider/model ID, or ordinary settings
    /// when no model is supplied. Invalid unselected model entries stay dormant.
    pub fn compaction_for_model(
        &self,
        model: Option<(&str, &str)>,
    ) -> Result<CompactionSettings, CompactionSettingError> {
        self.compaction_tokens.resolve(self.compaction, model)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPreference {
    SteeringMode(QueueModeSetting),
    FollowUpMode(QueueModeSetting),
    AutoCompaction(bool),
    AutoRetry(bool),
}

/// Interactive UI setting updates persisted atomically to global `settings.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiSettingUpdate {
    Theme(Option<String>),
    HideThinkingBlock(bool),
    OutputPad(u8),
    PresentationDensity(PresentationDensitySetting),
    PresentationIconSet(PresentationIconSetSetting),
    EditorPaddingX(u8),
    AutocompleteMaxVisible(u8),
    QuietStartup(QuietStartupSetting),
    ShowHardwareCursor(bool),
    TuiMode(TuiModeSetting),
    FullscreenExitOutput(FullscreenExitOutputSetting),
    FullscreenScrollbar(FullscreenScrollbarSetting),
    FullscreenCopyOnSelect(bool),
    TreeFilterMode(TreeFilterModeSetting),
    DoubleEscapeAction(DoubleEscapeActionSetting),
    MermaidMode(MermaidModeSetting),
    DefaultModel {
        provider: String,
        model: String,
    },
    EnabledModels(Option<Vec<String>>),
    DefaultThinkingLevel(ThinkingLevelSetting),
    ModelThinkingLevel {
        model_key: String,
        level: Option<ThinkingLevelSetting>,
    },
    ShowImages(bool),
    AutoResizeImages(bool),
    BlockImages(bool),
    EnableSkillCommands(bool),
    DefaultProjectTrust(DefaultProjectTrust),
    Transport(TransportSetting),
    SteeringMode(QueueModeSetting),
    FollowUpMode(QueueModeSetting),
    AutoCompaction(bool),
}
