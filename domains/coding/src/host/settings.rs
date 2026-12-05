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

/// Generation-local settings, scoped resource paths, and diagnostics derived from
/// a [`SettingsSnapshot`] without mutating the caller's host [`Config`].
#[derive(Debug, Clone, Default)]
pub(crate) struct GenerationSettings {
    pub values: SettingsValues,
    pub raw_effective: serde_json::Map<String, serde_json::Value>,
    pub skill_paths: Vec<PathBuf>,
    pub prompt_paths: Vec<PathBuf>,
    pub diagnostics: Vec<ResourceDiagnostic>,
}

impl GenerationSettings {
    pub(crate) fn from_snapshot(config: &Config, settings: &SettingsSnapshot) -> Self {
        let mut values = settings.effective().clone();
        // Pi treats the proxy as process/bootstrap configuration. A trusted
        // project may tune request behavior, but cannot redirect HTTP traffic.
        values.http_proxy = settings.global().http_proxy.clone();
        let raw_effective = settings.raw_effective().clone();
        let diagnostics = settings
            .diagnostics()
            .iter()
            .map(|diagnostic| ResourceDiagnostic {
                kind: DiagnosticKind::Warning,
                message: diagnostic.message.clone(),
                path: diagnostic.path.clone(),
            })
            .collect();
        let skill_paths = scoped_setting_paths(
            &settings.global().skills,
            &config.agent_dir,
            &settings.project().skills,
            &config.cwd.join(".pi"),
        );
        let prompt_paths = scoped_setting_paths(
            &settings.global().prompts,
            &config.agent_dir,
            &settings.project().prompts,
            &config.cwd.join(".pi"),
        );
        Self {
            values,
            raw_effective,
            skill_paths,
            prompt_paths,
            diagnostics,
        }
    }

    pub(crate) fn load(settings: &SettingsManager, config: &Config, project_trusted: bool) -> Self {
        let snapshot = settings.load(&SettingsContext::new(&config.cwd, project_trusted));
        Self::from_snapshot(config, &snapshot)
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
        .shell_executor(Arc::new(crate::session::CodingShellExecutor::new(
            settings.shell_path.as_deref().map(expand_tilde_path),
            settings.shell_command_prefix.clone(),
        )))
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
