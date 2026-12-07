use pi_settings::{SettingsContext, SettingsManager};
use serde_json::json;

use super::*;

#[test]
fn current_network_settings_build_generation_local_transport_configuration() {
    let mut settings = SettingsValues {
        http_proxy: Some("http://proxy.example:8080".to_string()),
        http_idle_timeout_ms: 321_000,
        transport: TransportSetting::WebsocketCached,
        websocket_connect_timeout_ms: Some(9_876),
        ..SettingsValues::default()
    };
    settings.retry.provider = pi_settings::ProviderRetrySettings {
        timeout_ms: Some(12_345),
        max_retries: Some(2),
        max_retry_delay_ms: 4_567,
    };

    let transport = provider_transport_config(&settings);
    assert_eq!(transport.timeout, Some(Duration::from_millis(12_345)));
    assert_eq!(
        transport.proxy.as_deref(),
        Some("http://proxy.example:8080")
    );
    assert_eq!(transport.max_retries, 2);
    assert_eq!(transport.max_retry_delay, Duration::from_millis(4_567));
    let codex = codex_transport_options(&settings);
    assert_eq!(codex.transport, CodexTransport::WebsocketCached);
    assert_eq!(
        codex.websocket_connect_timeout,
        Some(Duration::from_millis(9_876))
    );
    assert_eq!(
        codex.websocket_idle_timeout,
        Some(Duration::from_millis(12_345))
    );
    assert!(codex.http_proxy_configured);

    settings.retry.provider.timeout_ms = None;
    assert_eq!(
        provider_transport_config(&settings).timeout,
        Some(Duration::from_millis(321_000))
    );
    settings.websocket_connect_timeout_ms = Some(0);
    assert_eq!(
        codex_transport_options(&settings).websocket_connect_timeout,
        None
    );
}

#[test]
fn network_defaults_and_disabled_timeouts_keep_transport_semantics() {
    let mut settings = SettingsValues::default();
    let transport = provider_transport_config(&settings);
    assert_eq!(transport.timeout, Some(Duration::from_secs(300)));
    assert_eq!(transport.max_retries, 0);
    assert_eq!(transport.max_retry_delay, Duration::from_secs(60));
    assert_eq!(
        transport.user_agent,
        Some(format!("pi-rs/{}", env!("CARGO_PKG_VERSION")))
    );
    assert!(transport.proxy.is_none());
    let codex = codex_transport_options(&settings);
    assert_eq!(codex.transport, CodexTransport::Auto);
    assert_eq!(
        codex.websocket_connect_timeout,
        Some(Duration::from_secs(15))
    );
    assert!(!codex.http_proxy_configured);
    assert!(codex.base_url.is_none());

    settings.http_idle_timeout_ms = 0;
    settings.http_proxy = Some(" \t".into());
    // The HTTP transport interprets Some(0) itself; the WebSocket option uses None.
    assert_eq!(
        provider_transport_config(&settings).timeout,
        Some(Duration::ZERO)
    );
    let codex = codex_transport_options(&settings);
    assert_eq!(codex.websocket_idle_timeout, None);
    assert!(!codex.http_proxy_configured);
    for (setting, expected) in [
        (TransportSetting::Sse, CodexTransport::Sse),
        (TransportSetting::Websocket, CodexTransport::Websocket),
    ] {
        settings.transport = setting;
        assert_eq!(codex_transport_options(&settings).transport, expected);
    }
}

#[test]
fn product_thinking_defaults_to_pi_medium() {
    assert_eq!(settings_thinking_level(None, None), ThinkingLevel::Medium);
}

#[test]
fn explicit_thinking_wins_and_settings_budgets_and_queues_are_preserved() {
    for (configured, expected) in [
        (ThinkingLevelSetting::Off, ThinkingLevel::Off),
        (ThinkingLevelSetting::Minimal, ThinkingLevel::Minimal),
        (ThinkingLevelSetting::Low, ThinkingLevel::Low),
        (ThinkingLevelSetting::Medium, ThinkingLevel::Medium),
        (ThinkingLevelSetting::High, ThinkingLevel::High),
        (ThinkingLevelSetting::XHigh, ThinkingLevel::XHigh),
        (ThinkingLevelSetting::Max, ThinkingLevel::Max),
    ] {
        assert_eq!(settings_thinking_level(None, Some(configured)), expected);
        assert_eq!(
            settings_thinking_level(Some(ThinkingLevel::Off), Some(configured)),
            ThinkingLevel::Off
        );
    }
    let settings = SettingsValues {
        thinking_budgets: Some(pi_settings::ThinkingBudgetsSettings {
            minimal: Some(111),
            low: None,
            medium: Some(555),
            high: Some(999),
        }),
        ..SettingsValues::default()
    };
    assert_eq!(
        settings_thinking_budgets(&settings),
        Some(ThinkingBudgets {
            minimal: Some(111),
            low: None,
            medium: Some(555),
            high: Some(999),
        })
    );
    assert_eq!(settings_thinking_budgets(&SettingsValues::default()), None);
    assert_eq!(settings_queue_mode(QueueModeSetting::All), QueueMode::All);
    assert_eq!(
        settings_queue_mode(QueueModeSetting::OneAtATime),
        QueueMode::OneAtATime
    );
}

#[test]
fn current_setting_paths_use_scope_bases_and_expand_tilde() {
    let directory = tempfile::tempdir().unwrap();
    let global = directory.path().join("agent");
    let project = directory.path().join("project/.pi");
    let absolute = directory.path().join("absolute/skill");
    let resolved = scoped_setting_paths(
        &["skills/global".to_string()],
        &global,
        &[
            "../shared".to_string(),
            absolute.to_string_lossy().into_owned(),
        ],
        &project,
    );
    assert_eq!(resolved[0], global.join("skills/global"));
    assert_eq!(resolved[1], project.join("../shared"));
    assert_eq!(resolved[2], absolute);
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        assert_eq!(expand_tilde_path("~"), home);
        assert_eq!(setting_path("~/skills", &global), home.join("skills"));
    }
}

#[test]
fn generation_settings_retains_global_proxy_scoped_roots_and_diagnostics() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let cwd = directory.path().join("project");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(cwd.join(".pi")).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        json!({
            "httpProxy": "http://global.example:8080",
            "httpIdleTimeoutMs": 111,
            "skills": ["global-skills"],
            "prompts": ["global-prompts"],
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        cwd.join(".pi/settings.json"),
        json!({
            "httpProxy": "http://project.example:8080",
            "httpIdleTimeoutMs": 222,
            "skills": ["project-skills"],
            "prompts": ["project-prompts"],
            "shellPath": 7,
        })
        .to_string(),
    )
    .unwrap();
    let manager = SettingsManager::new(&agent_dir);
    let snapshot = manager.load(&SettingsContext::new(&cwd, true));
    assert!(!snapshot.diagnostics().is_empty());
    let mut config = Config::new(cwd.clone(), agent_dir.clone());
    config.features = crate::Features::none();
    config.model = Some("explicit-model".into());
    let old_path = config.session_path.clone();

    let resolved = GenerationSettings::from_snapshot(&config, &snapshot);
    let mut expected = snapshot.effective().clone();
    expected.http_proxy = snapshot.global().http_proxy.clone();
    assert_eq!(resolved.values, expected);
    assert_eq!(resolved.values.http_idle_timeout_ms, 222);
    assert_eq!(
        resolved.skill_paths,
        [
            agent_dir.join("global-skills"),
            cwd.join(".pi/project-skills")
        ]
    );
    assert_eq!(
        resolved.prompt_paths,
        [
            agent_dir.join("global-prompts"),
            cwd.join(".pi/project-prompts")
        ]
    );
    assert_eq!(resolved.diagnostics.len(), snapshot.diagnostics().len());
    for (actual, original) in resolved.diagnostics.iter().zip(snapshot.diagnostics()) {
        assert_eq!(actual.kind, pi::runtime::DiagnosticKind::Warning);
        assert_eq!(actual.path.as_deref(), Some(original.path.as_path()));
        assert_eq!(actual.message, original.message);
    }
    assert_eq!(config.features, crate::Features::none());
    assert_eq!(config.model.as_deref(), Some("explicit-model"));
    assert_eq!(config.session_path, old_path);

    let untrusted = GenerationSettings::from_snapshot(
        &config,
        &manager.load(&SettingsContext::new(&cwd, false)),
    );
    assert_eq!(untrusted.values.http_idle_timeout_ms, 111);
    assert_eq!(untrusted.skill_paths, [agent_dir.join("global-skills")]);
    assert_eq!(untrusted.prompt_paths, [agent_dir.join("global-prompts")]);
    assert!(untrusted.diagnostics.is_empty());
}

#[test]
fn session_options_only_adapt_settings_and_keep_model_inputs_distinct() {
    let settings = SettingsValues {
        default_provider: Some("settings-provider".into()),
        default_model: Some("settings-model".into()),
        compaction: pi_settings::CompactionSettings {
            enabled: false,
            reserve_tokens: 123,
            keep_recent_tokens: 456,
        },
        branch_summary: pi_settings::BranchSummarySettings {
            reserve_tokens: 789,
            skip_prompt: false,
        },
        retry: pi_settings::RetrySettings {
            enabled: false,
            max_retries: 8,
            base_delay_ms: 25,
            provider: pi_settings::ProviderRetrySettings::default(),
        },
        shell_path: Some("~/bin/shell".into()),
        shell_command_prefix: Some("source init.sh".into()),
        ..SettingsValues::default()
    };
    let request =
        initial_model_request(Some("explicit-provider"), Some("explicit-model"), &settings);
    assert_eq!(
        request.requested_provider,
        Some(ProviderId::new("explicit-provider"))
    );
    assert_eq!(request.requested_model.as_deref(), Some("explicit-model"));
    assert_eq!(
        request.settings_provider,
        Some(ProviderId::new("settings-provider"))
    );
    assert_eq!(request.settings_model.as_deref(), Some("settings-model"));
    assert!(request.session_model.is_none());
    let options = session_options(&settings, request.clone(), Path::new("."));
    assert_eq!(options.initial_model, request);
    assert_eq!(
        options.compaction,
        CompactionSettings {
            enabled: false,
            reserve_tokens: 123,
            keep_recent_tokens: 456,
        }
    );
    assert_eq!(options.branch_summary_reserve_tokens, Some(789));
    assert_eq!(
        options.retry,
        AutoRetrySettings {
            enabled: false,
            max_retries: 8,
            base_delay_ms: 25,
        }
    );
    assert!(options.shell_executor.is_some());
    assert!(options.compaction_policy.is_some());
    assert!(options.additional_active_tools.is_empty());
    assert_eq!(options.runtime_inventory, Default::default());
    assert!(options.context_window.is_none());
    let request = initial_model_request(None, None, &settings);
    assert!(request.requested_provider.is_none());
    assert!(request.requested_model.is_none());
    assert_eq!(request.settings_model, settings.default_model);
}

#[test]
fn js_effective_settings_populates_defaults_and_preserves_custom_keys() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let project_dir = directory.path().join("project");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(project_dir.join(".pi")).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        json!({
            "theme": "dark",
            "customExtensionSetting": { "nested": 42 }
        })
        .to_string(),
    )
    .unwrap();
    let config = Config::new(project_dir.clone(), agent_dir.clone());
    let manager = SettingsManager::new(&agent_dir);
    let settings = GenerationSettings::load(&manager, &config, true);
    let projected = settings.js_effective_settings();

    assert_eq!(projected["theme"], "dark");
    assert_eq!(projected["customExtensionSetting"]["nested"], 42);
    assert_eq!(
        projected["compaction"],
        json!({
            "enabled": true,
            "reserveTokens": 16_384,
            "keepRecentTokens": 20_000,
        })
    );
    assert_eq!(projected["codemode"]["mode"], "on");
    assert_eq!(projected["codemode"]["inlineBudget"], 3000);
    assert!(projected.get("defaultTools").is_none());
}
