//! Semantic configuration for [`crate::StarlinePlugin`].
//!
//! Reads cleanly from both `settings.json`'s `"starline"` namespace and legacy
//! `~/.pi/agent/starline.json` layouts (`icons.mode`, `pill.segments`, `colors`, `probes`).

use std::collections::BTreeMap;

use serde_json::{Map, Value};

/// Icon rendering style for Starline pills.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StarlineIconMode {
    /// Powerline half-circle caps and Nerd Font glyphs (falls back to ASCII when host requests `ascii_only`).
    #[default]
    Nerd,
    /// Pure ASCII pill brackets and symbols.
    Ascii,
}

impl StarlineIconMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nerd => "nerd",
            Self::Ascii => "ascii",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "nerd" | "nerdfont" | "unicode" => Some(Self::Nerd),
            "ascii" | "plain" => Some(Self::Ascii),
            _ => None,
        }
    }

    pub const fn toggle(self) -> Self {
        match self {
            Self::Nerd => Self::Ascii,
            Self::Ascii => Self::Nerd,
        }
    }
}

/// Ordered pill segment identifiers supported by native Starline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StarlineSegment {
    Model,
    Thinking,
    Cwd,
    Git,
    Runtime,
    Context,
    Cost,
    Queue,
    Subagents,
    Tps,
    Tree,
    Session,
    Duration,
    ExtensionStatuses,
}

impl StarlineSegment {
    pub const ALL: &'static [Self] = &[
        Self::Model,
        Self::Thinking,
        Self::Cwd,
        Self::Git,
        Self::Runtime,
        Self::Context,
        Self::Cost,
        Self::Queue,
        Self::Subagents,
        Self::Tps,
        Self::Tree,
        Self::Session,
        Self::Duration,
        Self::ExtensionStatuses,
    ];

    pub const DEFAULT_ORDER: &'static [Self] = &[
        Self::Model,
        Self::Thinking,
        Self::Cwd,
        Self::Git,
        Self::Context,
        Self::Cost,
        Self::Queue,
        Self::Subagents,
        Self::Tps,
        Self::Tree,
        Self::ExtensionStatuses,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Thinking => "thinking",
            Self::Cwd => "cwd",
            Self::Git => "git",
            Self::Runtime => "runtime",
            Self::Context => "context",
            Self::Cost => "cost",
            Self::Queue => "queue",
            Self::Subagents => "subagents",
            Self::Tps => "tps",
            Self::Tree => "tree",
            Self::Session => "session",
            Self::Duration => "duration",
            Self::ExtensionStatuses => "extension_statuses",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Model => "Model",
            Self::Thinking => "Thinking",
            Self::Cwd => "Working directory",
            Self::Git => "Git status",
            Self::Runtime => "Project runtime",
            Self::Context => "Context usage",
            Self::Cost => "Session cost",
            Self::Queue => "Message queue",
            Self::Subagents => "Subagents",
            Self::Tps => "Throughput (tok/s)",
            Self::Tree => "Session tree",
            Self::Session => "Session name",
            Self::Duration => "Turn duration",
            Self::ExtensionStatuses => "Extension statuses",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "model" => Some(Self::Model),
            "thinking" => Some(Self::Thinking),
            "cwd" | "dir" | "directory" | "pwd" => Some(Self::Cwd),
            "git" | "branch" => Some(Self::Git),
            "runtime" | "lang" | "toolchain" => Some(Self::Runtime),
            "context" | "ctx" => Some(Self::Context),
            "cost" | "usage" | "tokens" => Some(Self::Cost),
            "queue" => Some(Self::Queue),
            "subagents" | "agents" => Some(Self::Subagents),
            "tps" | "speed" => Some(Self::Tps),
            "tree" => Some(Self::Tree),
            "session" => Some(Self::Session),
            "duration" | "elapsed" => Some(Self::Duration),
            "extension_statuses" | "extensions" | "statuses" => Some(Self::ExtensionStatuses),
            _ => None,
        }
    }

    pub const fn is_clickable(self) -> bool {
        matches!(
            self,
            Self::Model
                | Self::Thinking
                | Self::Git
                | Self::Context
                | Self::Queue
                | Self::Subagents
                | Self::Tps
                | Self::Tree
                | Self::Session
        )
    }

    pub const fn has_popover(self) -> bool {
        matches!(
            self,
            Self::Model
                | Self::Thinking
                | Self::Git
                | Self::Context
                | Self::Queue
                | Self::Subagents
                | Self::Tps
                | Self::Tree
        )
    }

    /// Lower number means higher priority to remain visible when terminal width is tight.
    pub const fn drop_priority(self) -> u8 {
        match self {
            Self::Model => 0,
            Self::Context => 1,
            Self::Queue => 2,
            Self::Subagents => 3,
            Self::Thinking => 4,
            Self::Git => 5,
            Self::Cwd => 6,
            Self::Cost => 7,
            Self::Tps => 8,
            Self::Duration => 9,
            Self::Runtime => 10,
            Self::Tree => 11,
            Self::Session => 12,
            Self::ExtensionStatuses => 13,
        }
    }
}

/// Optional background probe toggles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StarlineProbesConfig {
    pub git: bool,
    pub runtime: bool,
    pub git_pr: bool,
}

impl Default for StarlineProbesConfig {
    fn default() -> Self {
        Self {
            git: true,
            runtime: true,
            git_pr: false,
        }
    }
}

/// Effective immutable configuration for one generation of [`crate::StarlinePlugin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StarlineConfig {
    /// Opt-in gate. When `false`, the footer widget reports height `0` so stock Pi footer renders.
    pub enabled: bool,
    pub icon_mode: StarlineIconMode,
    pub segments: Vec<StarlineSegment>,
    /// Optional color overrides keyed by segment name (theme token key or `#RRGGBB`).
    pub colors: BTreeMap<String, String>,
    pub probes: StarlineProbesConfig,
    /// Optional top-border composer hint showing compact active run metrics.
    pub show_editor_hint: bool,
}

impl Default for StarlineConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            icon_mode: StarlineIconMode::Nerd,
            segments: StarlineSegment::DEFAULT_ORDER.to_vec(),
            colors: BTreeMap::new(),
            probes: StarlineProbesConfig::default(),
            show_editor_hint: false,
        }
    }
}

impl StarlineConfig {
    /// Decodes a [`StarlineConfig`] from an optional JSON settings object.
    ///
    /// Accepts both the canonical `settings.json` `"starline"` schema and legacy
    /// `starline.json` nested keys (`icons.mode`, `pill.segments`, `colors`, `probes`).
    pub fn from_settings(raw: Option<&Value>) -> Self {
        let mut cfg = Self::default();
        let Some(Value::Object(obj)) = raw else {
            return cfg;
        };

        if let Some(enabled) = obj.get("enabled").and_then(Value::as_bool) {
            cfg.enabled = enabled;
        }

        let icon_mode_str = obj
            .get("icons")
            .and_then(Value::as_object)
            .and_then(|icons| icons.get("mode"))
            .and_then(Value::as_str)
            .or_else(|| obj.get("iconMode").and_then(Value::as_str));
        if let Some(mode_str) = icon_mode_str
            && let Some(mode) = StarlineIconMode::parse(mode_str)
        {
            cfg.icon_mode = mode;
        }

        let segments_arr = obj
            .get("pill")
            .and_then(Value::as_object)
            .and_then(|pill| pill.get("segments"))
            .and_then(Value::as_array)
            .or_else(|| obj.get("segments").and_then(Value::as_array));
        if let Some(items) = segments_arr {
            let mut parsed = Vec::new();
            for item in items {
                if let Some(name) = item.as_str()
                    && let Some(seg) = StarlineSegment::parse(name)
                    && !parsed.contains(&seg)
                {
                    parsed.push(seg);
                }
            }
            if !parsed.is_empty() {
                cfg.segments = parsed;
            }
        }

        if let Some(Value::Object(colors)) = obj.get("colors") {
            for (k, v) in colors {
                if let Some(spec) = v.as_str() {
                    let trimmed = spec.trim();
                    if !trimmed.is_empty() {
                        cfg.colors
                            .insert(k.trim().to_ascii_lowercase(), trimmed.to_string());
                    }
                }
            }
        }

        if let Some(Value::Object(probes)) = obj.get("probes") {
            if let Some(git) = probes.get("git").and_then(Value::as_bool) {
                cfg.probes.git = git;
            }
            if let Some(runtime) = probes.get("runtime").and_then(Value::as_bool) {
                cfg.probes.runtime = runtime;
            }
            if let Some(git_pr) = probes
                .get("gitPr")
                .or_else(|| probes.get("git_pr"))
                .and_then(Value::as_bool)
            {
                cfg.probes.git_pr = git_pr;
            }
        }

        if let Some(hint) = obj
            .get("showEditorHint")
            .or_else(|| obj.get("editorHint"))
            .and_then(Value::as_bool)
        {
            cfg.show_editor_hint = hint;
        }

        cfg
    }

    pub fn has_segment(&self, segment: StarlineSegment) -> bool {
        self.segments.contains(&segment)
    }

    pub fn git_probe_enabled(&self) -> bool {
        self.enabled && self.probes.git && self.has_segment(StarlineSegment::Git)
    }

    pub fn runtime_probe_enabled(&self) -> bool {
        self.enabled && self.probes.runtime && self.has_segment(StarlineSegment::Runtime)
    }

    pub fn color_override(&self, segment: StarlineSegment) -> Option<&str> {
        self.colors.get(segment.as_str()).map(String::as_str)
    }

    pub fn apply_patch(&mut self, patch: &StarlineConfigPatch) {
        if let Some(enabled) = patch.enabled {
            self.enabled = enabled;
        }
        if let Some(mode) = patch.icon_mode {
            self.icon_mode = mode;
        }
        if let Some(segments) = &patch.segments
            && !segments.is_empty()
        {
            self.segments = segments.clone();
        }
        if let Some(git) = patch.probe_git {
            self.probes.git = git;
        }
        if let Some(runtime) = patch.probe_runtime {
            self.probes.runtime = runtime;
        }
        if let Some(hint) = patch.show_editor_hint {
            self.show_editor_hint = hint;
        }
    }
}

/// Sparse settings patch emitted by `/starline` commands and the settings overlay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StarlineConfigPatch {
    pub enabled: Option<bool>,
    pub icon_mode: Option<StarlineIconMode>,
    pub segments: Option<Vec<StarlineSegment>>,
    pub probe_git: Option<bool>,
    pub probe_runtime: Option<bool>,
    pub show_editor_hint: Option<bool>,
}

impl StarlineConfigPatch {
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.icon_mode.is_none()
            && self.segments.is_none()
            && self.probe_git.is_none()
            && self.probe_runtime.is_none()
            && self.show_editor_hint.is_none()
    }

    pub fn to_json_value(&self) -> Value {
        let mut root = Map::new();
        if let Some(enabled) = self.enabled {
            root.insert("enabled".to_string(), Value::Bool(enabled));
        }
        if let Some(mode) = self.icon_mode {
            let mut icons = Map::new();
            icons.insert("mode".to_string(), Value::String(mode.as_str().to_string()));
            root.insert("icons".to_string(), Value::Object(icons));
        }
        if let Some(segments) = &self.segments {
            let mut pill = Map::new();
            pill.insert(
                "segments".to_string(),
                Value::Array(
                    segments
                        .iter()
                        .map(|s| Value::String(s.as_str().to_string()))
                        .collect(),
                ),
            );
            root.insert("pill".to_string(), Value::Object(pill));
        }
        if self.probe_git.is_some() || self.probe_runtime.is_some() {
            let mut probes = Map::new();
            if let Some(git) = self.probe_git {
                probes.insert("git".to_string(), Value::Bool(git));
            }
            if let Some(runtime) = self.probe_runtime {
                probes.insert("runtime".to_string(), Value::Bool(runtime));
            }
            root.insert("probes".to_string(), Value::Object(probes));
        }
        if let Some(show_hint) = self.show_editor_hint {
            root.insert("showEditorHint".to_string(), Value::Bool(show_hint));
        }
        Value::Object(root)
    }

    pub fn from_config_diff(base: &StarlineConfig, next: &StarlineConfig) -> Self {
        Self {
            enabled: (base.enabled != next.enabled).then_some(next.enabled),
            icon_mode: (base.icon_mode != next.icon_mode).then_some(next.icon_mode),
            segments: (base.segments != next.segments).then(|| next.segments.clone()),
            probe_git: (base.probes.git != next.probes.git).then_some(next.probes.git),
            probe_runtime: (base.probes.runtime != next.probes.runtime)
                .then_some(next.probes.runtime),
            show_editor_hint: (base.show_editor_hint != next.show_editor_hint)
                .then_some(next.show_editor_hint),
        }
    }
}
