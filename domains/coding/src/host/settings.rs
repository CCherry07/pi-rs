//! Product settings adapters. Domain crates consume their own typed options;
//! loading, trust resolution and generation activation remain with the factory.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use pi::ReqwestTransportConfig;
use pi::runtime::{DiagnosticKind, QueueMode, ResourceDiagnostic};
use pi::session::{
    AgentSessionOptions, AutoRetrySettings, CompactionSettings, CompactionSettingsResolver,
    InitialModelRequest, ModelSwitchPolicy, SessionError, SessionSetting, SessionSettingsWriter,
};
use pi_core::{ProviderId, ThinkingBudgets, ThinkingLevel};
use pi_plugin_openai::{CodexTransport, CodexTransportOptions};
use pi_settings::{
    QueueModeSetting, SettingsContext, SettingsManager, SettingsSnapshot, SettingsValues,
    ThinkingLevelSetting, TransportSetting,
};

use crate::{Config, expand_tilde_path};

/// Scoped resource plain paths and `+`/`-`/`!` override patterns (shared by `settings.skills` and `settings.prompts`).
#[derive(Debug, Clone, Default)]
pub(crate) struct ScopedResourceSettings {
    pub project_base: PathBuf,
    pub project_plain_paths: Vec<PathBuf>,
    pub project_patterns: Vec<String>,
    pub user_base: PathBuf,
    pub user_plain_paths: Vec<PathBuf>,
    pub user_patterns: Vec<String>,
    pub workspace_base: PathBuf,
    pub workspace_plain_paths: Vec<PathBuf>,
    pub workspace_patterns: Vec<String>,
}

/// Generation-local settings, scoped resource paths, and diagnostics derived from
/// a [`SettingsSnapshot`] without mutating the caller's host [`Config`].
#[derive(Debug, Clone, Default)]
pub(crate) struct GenerationSettings {
    pub values: SettingsValues,
    pub raw_effective: serde_json::Map<String, serde_json::Value>,
    pub skill_paths: Vec<PathBuf>,
    pub skill_settings: ScopedResourceSettings,
    pub js_skill_resources: Vec<pi_js_package_manager::ResolvedSkillResource>,
    pub extension_skill_paths: Vec<PathBuf>,
    pub prompt_paths: Vec<PathBuf>,
    pub prompt_settings: ScopedResourceSettings,
    pub js_prompt_resources: Vec<pi_js_package_manager::ResolvedPromptResource>,
    pub extension_prompt_paths: Vec<PathBuf>,
    pub theme_paths: Vec<PathBuf>,
    pub diagnostics: Vec<ResourceDiagnostic>,
}

impl GenerationSettings {
    pub(crate) fn from_snapshot(config: &Config, settings: &SettingsSnapshot) -> Self {
        let mut values = settings.effective().clone();
        // Pi treats the proxy as user/bootstrap configuration. A trusted
        // project may tune request behavior, but cannot redirect HTTP traffic;
        // user-owned `workspaces.json` presets may override the global proxy.
        values.http_proxy = settings
            .workspace()
            .http_proxy
            .clone()
            .or_else(|| settings.global().http_proxy.clone());
        let raw_effective = settings.raw_effective().clone();
        let diagnostics = settings
            .diagnostics()
            .iter()
            .map(|diagnostic| {
                ResourceDiagnostic::for_path(
                    DiagnosticKind::Warning,
                    diagnostic.path.clone(),
                    diagnostic.message.clone(),
                )
            })
            .collect();
        let mut skill_paths = scoped_setting_paths(
            &settings.global().skills,
            &config.agent_dir,
            &settings.project().skills,
            &config.cwd.join(".pi"),
        );
        skill_paths.extend(
            settings
                .workspace()
                .skills
                .iter()
                .map(|path| setting_path(path, &config.cwd)),
        );
        let project_base = config.cwd.join(".pi");
        let user_base = config.agent_dir.clone();
        let workspace_base = config.cwd.clone();
        let (skill_project_plain, skill_project_patterns) =
            pi::skills::split_patterns(&settings.project().skills);
        let (skill_user_plain, skill_user_patterns) =
            pi::skills::split_patterns(&settings.global().skills);
        let (skill_workspace_plain, skill_workspace_patterns) =
            pi::skills::split_patterns(&settings.workspace().skills);
        let skill_settings = ScopedResourceSettings {
            project_plain_paths: skill_project_plain
                .iter()
                .map(|path| setting_path(path, &project_base))
                .collect(),
            project_patterns: skill_project_patterns
                .iter()
                .map(|pattern| expand_pattern_tilde(pattern))
                .collect(),
            project_base: project_base.clone(),
            user_plain_paths: skill_user_plain
                .iter()
                .map(|path| setting_path(path, &user_base))
                .collect(),
            user_patterns: skill_user_patterns
                .iter()
                .map(|pattern| expand_pattern_tilde(pattern))
                .collect(),
            user_base: user_base.clone(),
            workspace_plain_paths: skill_workspace_plain
                .iter()
                .map(|path| setting_path(path, &workspace_base))
                .collect(),
            workspace_patterns: skill_workspace_patterns
                .iter()
                .map(|pattern| expand_pattern_tilde(pattern))
                .collect(),
            workspace_base: workspace_base.clone(),
        };
        let mut prompt_paths = scoped_setting_paths(
            &settings.global().prompts,
            &user_base,
            &settings.project().prompts,
            &project_base,
        );
        prompt_paths.extend(
            settings
                .workspace()
                .prompts
                .iter()
                .map(|path| setting_path(path, &workspace_base)),
        );
        let (project_plain, project_patterns) =
            pi::prompts::split_patterns(&settings.project().prompts);
        let (user_plain, user_patterns) = pi::prompts::split_patterns(&settings.global().prompts);
        let (workspace_plain, workspace_patterns) =
            pi::prompts::split_patterns(&settings.workspace().prompts);
        let prompt_settings = ScopedResourceSettings {
            project_plain_paths: project_plain
                .iter()
                .map(|path| setting_path(path, &project_base))
                .collect(),
            project_patterns: project_patterns
                .iter()
                .map(|pattern| expand_pattern_tilde(pattern))
                .collect(),
            project_base,
            user_plain_paths: user_plain
                .iter()
                .map(|path| setting_path(path, &user_base))
                .collect(),
            user_patterns: user_patterns
                .iter()
                .map(|pattern| expand_pattern_tilde(pattern))
                .collect(),
            user_base,
            workspace_plain_paths: workspace_plain
                .iter()
                .map(|path| setting_path(path, &workspace_base))
                .collect(),
            workspace_patterns: workspace_patterns
                .iter()
                .map(|pattern| expand_pattern_tilde(pattern))
                .collect(),
            workspace_base,
        };
        let mut theme_paths = scoped_setting_paths(
            &settings.global().themes,
            &config.agent_dir,
            &settings.project().themes,
            &config.cwd.join(".pi"),
        );
        theme_paths.extend(
            settings
                .workspace()
                .themes
                .iter()
                .map(|path| setting_path(path, &config.cwd)),
        );
        Self {
            values,
            raw_effective,
            skill_paths,
            skill_settings,
            js_skill_resources: Vec::new(),
            extension_skill_paths: Vec::new(),
            prompt_paths,
            prompt_settings,
            js_prompt_resources: Vec::new(),
            extension_prompt_paths: Vec::new(),
            theme_paths,
            diagnostics,
        }
    }

    pub(crate) fn load(settings: &SettingsManager, config: &Config, project_trusted: bool) -> Self {
        let context = config.settings_context(project_trusted);
        Self::load_with_context(settings, config, &context)
    }

    pub(crate) fn load_with_context(
        settings: &SettingsManager,
        config: &Config,
        context: &SettingsContext,
    ) -> Self {
        let snapshot = settings.load(context);
        Self::from_snapshot(config, &snapshot)
    }

    /// Projects effective settings with resolved product defaults for `pi.getSettings()`
    /// while preserving unknown extension-owned raw keys from `settings.json`.
    pub(crate) fn js_effective_settings(&self) -> serde_json::Value {
        let mut base = serde_json::json!({
            "compaction": {
                "enabled": self.values.compaction.enabled,
                "reserveTokens": self.values.compaction.reserve_tokens,
                "keepRecentTokens": self.values.compaction.keep_recent_tokens,
            },
            "branchSummary": {
                "reserveTokens": self.values.branch_summary.reserve_tokens,
                "skipPrompt": self.values.branch_summary.skip_prompt,
            },
            "retry": {
                "enabled": self.values.retry.enabled,
                "maxRetries": self.values.retry.max_retries,
                "baseDelayMs": self.values.retry.base_delay_ms,
            },
            "codemode": {
                "mode": match self.values.codemode.mode {
                    pi_settings::CodemodeModeSetting::On => "on",
                    pi_settings::CodemodeModeSetting::Only => "only",
                },
                "inlineBudget": self.values.codemode.inline_budget,
            },
            "images": {
                "autoResize": self.values.images.auto_resize,
                "blockImages": self.values.images.block_images,
            },
            "terminal": {
                "showImages": self.values.terminal.show_images,
                "imageWidthCells": self.values.terminal.image_width_cells,
            },
            "steeringMode": match self.values.steering_mode {
                QueueModeSetting::All => "all",
                QueueModeSetting::OneAtATime => "one-at-a-time",
            },
            "followUpMode": match self.values.follow_up_mode {
                QueueModeSetting::All => "all",
                QueueModeSetting::OneAtATime => "one-at-a-time",
            },
            "enableSkillCommands": self.values.enable_skill_commands,
            "hideThinkingBlock": self.values.hide_thinking_block,
            "outputPad": self.values.output_pad,
            "editorPaddingX": self.values.editor_padding_x,
            "autocompleteMaxVisible": self.values.autocomplete_max_visible,
            "fullscreenCopyOnSelect": self.values.fullscreen_copy_on_select,
        });
        if let serde_json::Value::Object(target) = &mut base {
            merge_json_maps(target, &self.raw_effective);
            let compaction = target
                .entry("compaction")
                .or_insert_with(|| serde_json::json!({}));
            if !compaction.is_object() {
                *compaction = serde_json::json!({});
            }
            if let serde_json::Value::Object(compaction_map) = compaction {
                compaction_map.insert(
                    "enabled".to_string(),
                    serde_json::Value::Bool(self.values.compaction.enabled),
                );
                compaction_map.insert(
                    "reserveTokens".to_string(),
                    serde_json::json!(self.values.compaction.reserve_tokens),
                );
                compaction_map.insert(
                    "keepRecentTokens".to_string(),
                    serde_json::json!(self.values.compaction.keep_recent_tokens),
                );
            }
        }
        base
    }
}

fn merge_json_maps(
    target: &mut serde_json::Map<String, serde_json::Value>,
    overrides: &serde_json::Map<String, serde_json::Value>,
) {
    for (key, value) in overrides {
        match (target.get_mut(key), value) {
            (Some(serde_json::Value::Object(existing)), serde_json::Value::Object(incoming)) => {
                merge_json_maps(existing, incoming);
            }
            _ => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

pub(crate) fn scoped_setting_paths(
    global: &[String],
    global_base: &Path,
    project: &[String],
    project_base: &Path,
) -> Vec<PathBuf> {
    global
        .iter()
        .map(|path| setting_path(path, global_base))
        .chain(project.iter().map(|path| setting_path(path, project_base)))
        .collect()
}

pub(crate) fn setting_path(path: &str, base: &Path) -> PathBuf {
    let path = expand_tilde_path(path);
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

fn expand_pattern_tilde(pattern: &str) -> String {
    if let Some(first) = pattern.chars().next()
        && matches!(first, '!' | '+' | '-')
    {
        let rest = &pattern[first.len_utf8()..];
        let expanded = expand_tilde_path(rest);
        return format!("{first}{}", expanded.to_string_lossy());
    }
    expand_tilde_path(pattern).to_string_lossy().into_owned()
}

pub(crate) fn provider_transport_config(settings: &SettingsValues) -> ReqwestTransportConfig {
    let provider_retry = settings.retry.provider;
    let timeout_ms = provider_retry
        .timeout_ms
        .unwrap_or(settings.http_idle_timeout_ms);
    ReqwestTransportConfig {
        timeout: Some(Duration::from_millis(timeout_ms)),
        connect_timeout: None,
        stream_idle_timeout: None,
        tcp_keepalive: None,
        user_agent: Some(format!("pi-rs/{}", env!("CARGO_PKG_VERSION"))),
        proxy: settings.http_proxy.clone(),
        max_retries: provider_retry.max_retries.unwrap_or(0),
        max_retry_delay: Duration::from_millis(provider_retry.max_retry_delay_ms),
    }
}

pub(crate) fn codex_transport_options(settings: &SettingsValues) -> CodexTransportOptions {
    let timeout_ms = settings
        .retry
        .provider
        .timeout_ms
        .unwrap_or(settings.http_idle_timeout_ms);
    CodexTransportOptions {
        transport: match settings.transport {
            TransportSetting::Sse => CodexTransport::Sse,
            TransportSetting::Websocket => CodexTransport::Websocket,
            TransportSetting::WebsocketCached => CodexTransport::WebsocketCached,
            TransportSetting::Auto => CodexTransport::Auto,
        },
        websocket_connect_timeout: settings
            .websocket_connect_timeout_ms
            .map_or(Some(Duration::from_secs(15)), |timeout_ms| {
                (timeout_ms != 0).then(|| Duration::from_millis(timeout_ms))
            }),
        websocket_idle_timeout: (timeout_ms != 0).then(|| Duration::from_millis(timeout_ms)),
        http_proxy_configured: settings
            .http_proxy
            .as_deref()
            .is_some_and(|proxy| !proxy.trim().is_empty()),
        base_url: None,
    }
}

pub(crate) fn initial_model_request(
    requested_provider: Option<&str>,
    requested_model: Option<&str>,
    settings: &SettingsValues,
) -> InitialModelRequest {
    InitialModelRequest {
        requested_provider: requested_provider.map(ProviderId::new),
        requested_model: requested_model.map(str::to_string),
        settings_provider: settings.default_provider.clone().map(ProviderId::new),
        settings_model: settings.default_model.clone(),
        ..InitialModelRequest::default()
    }
}

pub(crate) fn settings_queue_mode(mode: QueueModeSetting) -> QueueMode {
    match mode {
        QueueModeSetting::All => QueueMode::All,
        QueueModeSetting::OneAtATime => QueueMode::OneAtATime,
    }
}

pub(crate) fn settings_thinking_level(
    explicit: Option<ThinkingLevel>,
    configured: Option<ThinkingLevelSetting>,
) -> ThinkingLevel {
    if let Some(level) = explicit {
        return level;
    }
    match configured {
        Some(ThinkingLevelSetting::Off) => ThinkingLevel::Off,
        Some(ThinkingLevelSetting::Minimal) => ThinkingLevel::Minimal,
        Some(ThinkingLevelSetting::Low) => ThinkingLevel::Low,
        Some(ThinkingLevelSetting::Medium) => ThinkingLevel::Medium,
        Some(ThinkingLevelSetting::High) => ThinkingLevel::High,
        Some(ThinkingLevelSetting::XHigh) => ThinkingLevel::XHigh,
        Some(ThinkingLevelSetting::Max) => ThinkingLevel::Max,
        None => ThinkingLevel::Medium,
    }
}

pub(crate) fn settings_thinking_budgets(settings: &SettingsValues) -> Option<ThinkingBudgets> {
    settings.thinking_budgets.map(|budgets| ThinkingBudgets {
        minimal: budgets.minimal,
        low: budgets.low,
        medium: budgets.medium,
        high: budgets.high,
    })
}

pub(crate) fn session_compaction_settings(
    settings: pi_settings::CompactionSettings,
) -> CompactionSettings {
    CompactionSettings {
        enabled: settings.enabled,
        reserve_tokens: settings.reserve_tokens,
        keep_recent_tokens: settings.keep_recent_tokens,
    }
}

struct CodingCompactionSettings(pi_settings::CompactionTokenSettings);

impl CompactionSettingsResolver for CodingCompactionSettings {
    fn resolve(
        &self,
        base: CompactionSettings,
        provider: &ProviderId,
        model: &pi_core::ModelId,
    ) -> Result<CompactionSettings, SessionError> {
        self.0
            .resolve(
                pi_settings::CompactionSettings {
                    enabled: base.enabled,
                    reserve_tokens: base.reserve_tokens,
                    keep_recent_tokens: base.keep_recent_tokens,
                },
                Some((provider.as_str(), model.as_str())),
            )
            .map(session_compaction_settings)
            .map_err(|error| SessionError::Runtime(error.to_string()))
    }
}

pub(crate) fn session_options(
    settings: &SettingsValues,
    initial_model: InitialModelRequest,
    default_cwd: &Path,
) -> AgentSessionOptions {
    AgentSessionOptions::default()
        .compaction(session_compaction_settings(settings.compaction))
        .compaction_settings_resolver(Arc::new(CodingCompactionSettings(
            settings.compaction_tokens.clone(),
        )))
        .branch_summary_reserve_tokens(settings.branch_summary.reserve_tokens)
        .retry(AutoRetrySettings {
            enabled: settings.retry.enabled,
            max_retries: settings.retry.max_retries,
            base_delay_ms: settings.retry.base_delay_ms,
        })
        .initial_model(initial_model)
        .model_switch(ModelSwitchPolicy {
            scope_patterns: settings.enabled_models.clone().unwrap_or_default(),
            default_thinking_level: settings
                .default_thinking_level
                .map(|level| settings_thinking_level(None, Some(level))),
            model_thinking_levels: settings
                .model_thinking_levels
                .iter()
                .map(|(model, level)| (model.clone(), settings_thinking_level(None, Some(*level))))
                .collect(),
        })
        .shell_executor(Arc::new(
            crate::session::CodingShellExecutor::new(
                settings.shell_path.as_deref().map(expand_tilde_path),
                settings.shell_command_prefix.clone(),
            )
            .with_default_cwd(default_cwd),
        ))
        .compaction_policy(Arc::new(crate::session::CodingCompactionPolicy))
}

pub(crate) struct CodingSessionSettings(pub SettingsManager);

impl SessionSettingsWriter for CodingSessionSettings {
    fn write(&self, setting: SessionSetting) -> Result<(), String> {
        let queue_mode = |mode| match mode {
            QueueMode::All => QueueModeSetting::All,
            QueueMode::OneAtATime => QueueModeSetting::OneAtATime,
        };
        let preference = match setting {
            SessionSetting::SteeringMode(mode) => {
                pi_settings::SessionPreference::SteeringMode(queue_mode(mode))
            }
            SessionSetting::FollowUpMode(mode) => {
                pi_settings::SessionPreference::FollowUpMode(queue_mode(mode))
            }
            SessionSetting::AutoCompaction(enabled) => {
                pi_settings::SessionPreference::AutoCompaction(enabled)
            }
            SessionSetting::AutoRetry(enabled) => {
                pi_settings::SessionPreference::AutoRetry(enabled)
            }
        };
        self.0
            .set_session_preference(preference)
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
#[path = "compaction_tests.rs"]
mod compaction_tests;

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;
