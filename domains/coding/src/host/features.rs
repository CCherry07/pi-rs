/// Host ceiling for first-party product features.
///
/// The host permits all features by default; settings opt into Rust extensions.
/// Disabling a feature omits its built-in plugins and lifecycle work; it does not
/// remove compiled dependencies or restrict explicitly supplied plugins/tools.
/// The ceiling is captured by the host and reused across session replacements
/// and reloads. Each generation intersects it with `settings.json` feature
/// selections. Settings cannot re-enable a feature disabled by the host.
/// Feature-specific settings still apply when a feature is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Features {
    pub hashline: bool,
    pub memory: bool,
    pub subagents: bool,
    pub schedule: bool,
    pub skills: bool,
    pub prompt_templates: bool,
    pub session_transfer: bool,
    pub tidy: bool,
}

impl Features {
    /// Enable all first-party product features.
    pub const fn all() -> Self {
        Self {
            hashline: true,
            memory: true,
            subagents: true,
            schedule: true,
            skills: true,
            prompt_templates: true,
            session_transfer: true,
            tidy: true,
        }
    }

    /// Disable optional first-party features, retaining providers, core tools,
    /// session management and independently configured native/JS/MCP plugins.
    pub const fn none() -> Self {
        Self {
            hashline: false,
            memory: false,
            subagents: false,
            schedule: false,
            skills: false,
            prompt_templates: false,
            session_transfer: false,
            tidy: false,
        }
    }
}

impl Default for Features {
    fn default() -> Self {
        Self::all()
    }
}
