use std::fs;
use std::path::Path;

use pi_settings::{
    DefaultProjectTrust, FeatureSettings, FeatureSettingsPatch, PackageFilter, PackageSource,
    QueueModeSetting, SettingsContext, SettingsDiagnosticKind, SettingsError, SettingsManager,
    SettingsScope, TransportSetting,
};
use serde_json::{Value, json};

fn write_json(path: &Path, value: Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut encoded = serde_json::to_string_pretty(&value).unwrap();
    encoded.push('\n');
    fs::write(path, encoded).unwrap();
}

#[test]
fn feature_patches_preserve_latest_unedited_fields_and_unknown_features() {
    let root = tempfile::tempdir().unwrap();
    let manager = SettingsManager::new(root.path().join("agent"));
    let context = SettingsContext::new(root.path().join("project"), true);
    let path = manager.agent_dir().join("settings.json");
    write_json(&path, json!({"features": {"memory": true}}));
    manager.load(&context);
    // Another writer changes unrelated fields after the selector took its snapshot.
    write_json(
        &path,
        json!({
            "features": {"memory": true, "schedule": false, "futureFeature": {"enabled": true}},
            "packages": ["npm:example"], "theme": "dark"
        }),
    );

    let snapshot = manager
        .patch_features(
            &context,
            SettingsScope::Global,
            FeatureSettingsPatch {
                memory: Some(false),
                subagents: Some(false),
                ..Default::default()
            },
        )
        .unwrap();

    assert!(!snapshot.effective().features.memory);
    assert!(!snapshot.effective().features.subagents);
    assert!(!snapshot.effective().features.schedule);
    let saved: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(
        saved,
        json!({
            "features": {"memory": false, "subagents": false, "schedule": false, "futureFeature": {"enabled": true}},
            "packages": ["npm:example"], "theme": "dark"
        })
    );
}

#[test]
fn project_feature_patches_require_trust_and_retain_global_inheritance() {
    let root = tempfile::tempdir().unwrap();
    let manager = SettingsManager::new(root.path().join("agent"));
    let cwd = root.path().join("project");
    write_json(
        &manager.agent_dir().join("settings.json"),
        json!({"features": {"memory": false}}),
    );
    let patch = FeatureSettingsPatch {
        skills: Some(false),
        ..Default::default()
    };
    assert!(matches!(
        manager.patch_features(
            &SettingsContext::new(&cwd, false),
            SettingsScope::Project,
            patch
        ),
        Err(SettingsError::ProjectNotTrusted)
    ));
    assert!(!cwd.join(".pi").exists());

    let snapshot = manager
        .patch_features(
            &SettingsContext::new(&cwd, true),
            SettingsScope::Project,
            patch,
        )
        .unwrap();
    assert!(!snapshot.effective().features.memory);
    assert!(!snapshot.effective().features.skills);
    assert_eq!(snapshot.raw_project()["features"], json!({"skills": false}));
    assert!(snapshot.global().features.skills);
}

#[test]
fn feature_patches_refuse_malformed_documents_and_non_object_features() {
    let root = tempfile::tempdir().unwrap();
    let manager = SettingsManager::new(root.path());
    let context = SettingsContext::new(root.path(), false);
    let path = root.path().join("settings.json");
    for invalid in ["{", r#"{"features":false}"#, r#"{"features":null}"#] {
        write_json(&path, json!({"features": {"skills": false}}));
        manager.load(&context);
        fs::write(&path, invalid).unwrap();
        assert!(matches!(
            manager.patch_features(
                &context,
                SettingsScope::Global,
                FeatureSettingsPatch {
                    memory: Some(false),
                    ..Default::default()
                }
            ),
            Err(SettingsError::InvalidDocument { .. })
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
    }
}

#[test]
fn empty_feature_patch_does_not_create_settings() {
    let root = tempfile::tempdir().unwrap();
    let manager = SettingsManager::new(root.path().join("agent"));
    manager
        .patch_features(
            &SettingsContext::new(root.path(), false),
            SettingsScope::Global,
            FeatureSettingsPatch::default(),
        )
        .unwrap();
    assert!(!manager.agent_dir().exists());
}

#[test]
fn current_settings_deep_merge_nested_objects_and_replace_arrays() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    let cwd = root.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    write_json(
        &agent_dir.join("settings.json"),
        json!({
            "defaultProvider": "global-provider",
            "defaultProjectTrust": "always",
            "externalEditor": "nvim -f",
            "outputPad": 0,
            "terminal": {"showImages": false, "imageWidthCells": 72},
            "compaction": {"enabled": false, "reserveTokens": 10},
            "extensions": ["global.ts"],
            "futureUi": {"left": true, "shared": {"global": 1}}
        }),
    );
    write_json(
        &cwd.join(".pi/settings.json"),
        json!({
            "defaultModel": "project-model",
            "defaultProjectTrust": "never",
            "compaction": {"reserveTokens": 20},
            "extensions": ["project.ts"],
            "futureUi": {"right": true, "shared": {"project": 2}}
        }),
    );

    let snapshot = SettingsManager::new(&agent_dir).load(&SettingsContext::new(&cwd, true));

    assert_eq!(
        snapshot.effective().default_provider.as_deref(),
        Some("global-provider")
    );
    assert_eq!(
        snapshot.effective().default_model.as_deref(),
        Some("project-model")
    );
    assert!(!snapshot.effective().compaction.enabled);
    assert_eq!(snapshot.effective().compaction.reserve_tokens, 20);
    assert_eq!(snapshot.effective().extensions, ["project.ts"]);
    assert_eq!(
        snapshot.effective().external_editor.as_deref(),
        Some("nvim -f")
    );
    assert_eq!(snapshot.effective().output_pad, 0);
    assert!(!snapshot.effective().terminal.show_images);
    assert_eq!(snapshot.effective().terminal.image_width_cells, 72);
    assert_eq!(
        snapshot.default_project_trust(),
        DefaultProjectTrust::Always
    );
    assert_eq!(snapshot.raw_effective()["futureUi"]["left"], true);
    assert_eq!(snapshot.raw_effective()["futureUi"]["right"], true);
    assert_eq!(
        snapshot.raw_effective()["futureUi"]["shared"],
        json!({"global": 1, "project": 2})
    );
}

#[test]
fn untrusted_project_settings_are_never_read_and_reads_do_not_create_pi_directory() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    let cwd = root.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    let manager = SettingsManager::new(&agent_dir);

    let snapshot = manager.load(&SettingsContext::new(&cwd, false));

    assert!(!cwd.join(".pi").exists());
    assert!(!agent_dir.exists());
    assert!(!snapshot.project_trusted());
    assert!(snapshot.raw_project().is_empty());

    write_json(
        &cwd.join(".pi/settings.json"),
        json!({"defaultProvider": "project-provider"}),
    );
    let untrusted = manager.load(&SettingsContext::new(&cwd, false));
    let trusted = manager.load(&SettingsContext::new(&cwd, true));
    assert_eq!(untrusted.effective().default_provider, None);
    assert_eq!(
        trusted.effective().default_provider.as_deref(),
        Some("project-provider")
    );
}

#[test]
fn rust_extensions_default_off_and_merge_only_trusted_project_overrides() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    let cwd = root.path().join("project");
    let manager = SettingsManager::new(&agent_dir);
    let context = SettingsContext::new(&cwd, true);
    assert_eq!(
        manager.load(&context).effective().features,
        FeatureSettings {
            hashline: false,
            memory: false,
            subagents: false,
            schedule: false,
            skills: true,
            prompt_templates: true,
            session_transfer: true,
        }
    );
    write_json(
        &agent_dir.join("settings.json"),
        json!({"features": {
            "memory": false,
            "subagents": false,
            "schedule": false,
            "promptTemplates": false,
            "futureFeature": {"enabled": false}
        }}),
    );
    write_json(
        &cwd.join(".pi/settings.json"),
        json!({"features": {"memory": true, "skills": false, "sessionTransfer": false}}),
    );

    let trusted = manager.load(&context);
    assert_eq!(
        trusted.effective().features,
        FeatureSettings {
            hashline: false,
            memory: true,
            subagents: false,
            schedule: false,
            skills: false,
            prompt_templates: false,
            session_transfer: false,
        }
    );
    assert!(!trusted.global().features.memory);
    assert!(trusted.diagnostics().is_empty());
    assert_eq!(
        trusted.raw_effective()["features"]["futureFeature"]["enabled"],
        false
    );

    let untrusted = manager.load(&SettingsContext::new(&cwd, false));
    assert_eq!(untrusted.effective().features, trusted.global().features);
    assert!(untrusted.effective().features.skills);
    assert!(untrusted.effective().features.session_transfer);
    assert!(untrusted.raw_project().is_empty());
}

#[test]
fn invalid_feature_settings_are_localized_and_reported() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    let cwd = root.path().join("project");
    let path = agent_dir.join("settings.json");
    let manager = SettingsManager::new(&agent_dir);
    let context = SettingsContext::new(&cwd, false);
    write_json(
        &path,
        json!({"defaultModel": "retained", "features": {
            "memory": "false", "subagents": null, "schedule": 0, "skills": [],
            "promptTemplates": false, "sessionTransfer": false
        }}),
    );
    let snapshot = manager.load(&context);
    assert_eq!(
        snapshot.effective().default_model.as_deref(),
        Some("retained")
    );
    assert_eq!(
        snapshot.effective().features,
        FeatureSettings {
            prompt_templates: false,
            session_transfer: false,
            ..FeatureSettings::default()
        }
    );
    assert_eq!(snapshot.diagnostics().len(), 4);
    for diagnostic in snapshot.diagnostics() {
        assert_eq!(diagnostic.kind, SettingsDiagnosticKind::InvalidValue);
        assert_eq!(diagnostic.scope, SettingsScope::Global);
        assert_eq!(diagnostic.path, path);
        assert!(diagnostic.message.contains("must be a boolean"));
    }

    for value in [json!(false), json!([]), json!(null)] {
        write_json(&path, json!({"features": value}));
        let snapshot = manager.load(&context);
        assert_eq!(snapshot.effective().features, FeatureSettings::default());
        assert_eq!(snapshot.diagnostics().len(), 1);
        assert_eq!(
            snapshot.diagnostics()[0].message,
            "features must be an object"
        );
    }
}

#[test]
fn malformed_reload_retains_the_last_valid_document_for_that_scope() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    let cwd = root.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    let path = agent_dir.join("settings.json");
    write_json(
        &path,
        json!({"defaultProvider": "first", "features": {"schedule": false}}),
    );
    let manager = SettingsManager::new(&agent_dir);
    let context = SettingsContext::new(&cwd, false);
    assert_eq!(
        manager
            .load(&context)
            .effective()
            .default_provider
            .as_deref(),
        Some("first")
    );

    fs::write(&path, "{ definitely-not-json").unwrap();
    let retained = manager.load(&context);

    assert!(!retained.effective().features.schedule);

    assert_eq!(
        retained.effective().default_provider.as_deref(),
        Some("first")
    );
    assert!(
        retained
            .diagnostics()
            .iter()
            .any(|error| error.kind == SettingsDiagnosticKind::Parse)
    );

    write_json(&path, json!({"defaultProvider": "second"}));
    assert_eq!(
        manager
            .load(&context)
            .effective()
            .default_provider
            .as_deref(),
        Some("second")
    );
}

#[test]
fn historical_keys_are_preserved_but_have_no_effect() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    let cwd = root.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    write_json(
        &agent_dir.join("settings.json"),
        json!({
            "queueMode": "all",
            "websockets": true,
            "skills": {"enableSkillCommands": false, "customDirectories": ["old"]},
            "retry": {"maxDelayMs": 12}
        }),
    );

    let snapshot = SettingsManager::new(&agent_dir).load(&SettingsContext::new(&cwd, false));

    assert_eq!(
        snapshot.effective().steering_mode,
        QueueModeSetting::OneAtATime
    );
    assert_eq!(snapshot.effective().transport, TransportSetting::Auto);
    assert!(snapshot.effective().skills.is_empty());
    assert_eq!(
        snapshot.effective().retry.provider.max_retry_delay_ms,
        60_000
    );
    assert_eq!(snapshot.raw_global()["queueMode"], "all");
    assert_eq!(snapshot.raw_global()["websockets"], true);
}

#[test]
fn invalid_current_field_is_localized_and_reported() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    let cwd = root.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    write_json(
        &agent_dir.join("settings.json"),
        json!({
            "steeringMode": "several",
            "compaction": {"enabled": "yes"},
            "defaultModel": "still-valid"
        }),
    );

    let snapshot = SettingsManager::new(&agent_dir).load(&SettingsContext::new(&cwd, false));

    assert_eq!(
        snapshot.effective().default_model.as_deref(),
        Some("still-valid")
    );
    assert_eq!(
        snapshot.effective().steering_mode,
        QueueModeSetting::OneAtATime
    );
    assert!(snapshot.effective().compaction.enabled);
    assert_eq!(
        snapshot
            .diagnostics()
            .iter()
            .filter(|error| error.kind == SettingsDiagnosticKind::InvalidValue)
            .count(),
        2
    );
}

#[test]
fn current_timeout_values_accept_disabled_strings_and_floor_finite_numbers() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    let cwd = root.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    write_json(
        &agent_dir.join("settings.json"),
        json!({
            "httpIdleTimeoutMs": 1234.9,
            "websocketConnectTimeoutMs": "987.6"
        }),
    );

    let manager = SettingsManager::new(&agent_dir);
    let context = SettingsContext::new(&cwd, false);
    let snapshot = manager.load(&context);
    assert_eq!(snapshot.effective().http_idle_timeout_ms, 1_234);
    assert_eq!(snapshot.effective().websocket_connect_timeout_ms, Some(987));

    write_json(
        &agent_dir.join("settings.json"),
        json!({
            "httpIdleTimeoutMs": "disabled",
            "websocketConnectTimeoutMs": "DISABLED"
        }),
    );
    let snapshot = manager.load(&context);
    assert_eq!(snapshot.effective().http_idle_timeout_ms, 0);
    assert_eq!(snapshot.effective().websocket_connect_timeout_ms, Some(0));
}

#[test]
fn package_write_reloads_latest_file_and_preserves_unrelated_and_unknown_fields() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    let cwd = root.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    let path = agent_dir.join("settings.json");
    write_json(
        &path,
        json!({"packages": ["old"], "compaction": {"enabled": true}}),
    );
    let manager = SettingsManager::new(&agent_dir);
    let context = SettingsContext::new(&cwd, false);
    manager.load(&context);

    write_json(
        &path,
        json!({
            "packages": ["external"],
            "compaction": {"enabled": true, "reserveTokens": 123},
            "theme": "external-theme",
            "future": {"kept": true}
        }),
    );
    manager
        .replace_packages(
            &context,
            SettingsScope::Global,
            &[PackageSource::String("new".to_string())],
        )
        .unwrap();

    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["packages"], json!(["new"]));
    assert_eq!(saved["compaction"]["enabled"], true);
    assert_eq!(saved["compaction"]["reserveTokens"], 123);
    assert_eq!(saved["theme"], "external-theme");
    assert_eq!(saved["future"]["kept"], true);
    assert!(fs::read_to_string(path).unwrap().ends_with('\n'));
}

#[test]
fn project_write_requires_trust_and_only_then_creates_pi_directory() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    let cwd = root.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    let manager = SettingsManager::new(&agent_dir);
    let untrusted = SettingsContext::new(&cwd, false);

    assert!(matches!(
        manager.replace_packages(&untrusted, SettingsScope::Project, &[]),
        Err(SettingsError::ProjectNotTrusted)
    ));
    assert!(!cwd.join(".pi").exists());

    let trusted = SettingsContext::new(&cwd, true);
    manager
        .replace_packages(
            &trusted,
            SettingsScope::Project,
            &[PackageSource::String("local".to_string())],
        )
        .unwrap();
    assert!(cwd.join(".pi/settings.json").exists());
}

#[test]
fn malformed_disk_document_is_never_overwritten() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    let cwd = root.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    let path = agent_dir.join("settings.json");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(&path, "{ broken").unwrap();
    let manager = SettingsManager::new(&agent_dir);
    let context = SettingsContext::new(&cwd, false);

    assert!(matches!(
        manager.replace_packages(&context, SettingsScope::Global, &[]),
        Err(SettingsError::InvalidDocument { .. })
    ));
    assert_eq!(fs::read_to_string(path).unwrap(), "{ broken");
}

#[test]
fn package_filter_round_trips_current_resource_fields() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    let cwd = root.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    let manager = SettingsManager::new(&agent_dir);
    let context = SettingsContext::new(&cwd, false);
    let package = PackageSource::Filter(PackageFilter {
        source: "example".to_string(),
        autoload: Some(false),
        extensions: Some(vec!["extensions/*.ts".to_string()]),
        skills: Some(vec!["skills/*".to_string()]),
        prompts: Some(vec!["prompts/*".to_string()]),
        themes: Some(vec!["themes/*".to_string()]),
        extra: [("futureFilter".to_string(), json!(true))]
            .into_iter()
            .collect(),
    });

    let snapshot = manager
        .replace_packages(
            &context,
            SettingsScope::Global,
            std::slice::from_ref(&package),
        )
        .unwrap();

    assert_eq!(snapshot.global().packages, [package]);
    assert_eq!(snapshot.raw_global()["packages"][0]["futureFilter"], true);
}

#[test]
fn errors_can_be_drained_without_repeating_old_entries() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    let cwd = root.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(agent_dir.join("settings.json"), "[").unwrap();
    let manager = SettingsManager::new(&agent_dir);

    manager.load(&SettingsContext::new(&cwd, false));

    assert_eq!(manager.drain_errors().len(), 1);
    assert!(manager.drain_errors().is_empty());
}

#[test]
fn tui_parity_settings_round_trip_with_pi_defaults() {
    use pi_settings::{
        DoubleEscapeActionSetting, FullscreenExitOutputSetting, FullscreenScrollbarSetting,
        MermaidModeSetting, QuietStartupSetting, TreeFilterModeSetting, TuiModeSetting,
        UiSettingUpdate,
    };

    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    let cwd = root.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    let manager = SettingsManager::new(&agent_dir);
    let context = SettingsContext::new(&cwd, false);

    let initial = manager.load(&context);
    let eff = initial.effective();
    assert_eq!(eff.tui_mode, TuiModeSetting::Fullscreen);
    assert_eq!(
        eff.fullscreen_exit_output,
        FullscreenExitOutputSetting::Transcript
    );
    assert_eq!(eff.fullscreen_scrollbar, FullscreenScrollbarSetting::Auto);
    assert!(eff.fullscreen_copy_on_select);
    assert_eq!(eff.editor_padding_x, 0);
    assert_eq!(eff.autocomplete_max_visible, 5);
    assert_eq!(eff.quiet_startup, QuietStartupSetting::Off);
    assert_eq!(eff.show_hardware_cursor, None);
    assert_eq!(eff.markdown.code_block_indent, "  ");
    assert_eq!(eff.markdown.mermaid, MermaidModeSetting::Streaming);
    assert_eq!(eff.tree_filter_mode, TreeFilterModeSetting::Default);
    assert_eq!(eff.double_escape_action, DoubleEscapeActionSetting::Tree);

    for update in [
        UiSettingUpdate::TuiMode(TuiModeSetting::Regular),
        UiSettingUpdate::FullscreenExitOutput(FullscreenExitOutputSetting::ResumeHint),
        UiSettingUpdate::FullscreenScrollbar(FullscreenScrollbarSetting::Always),
        UiSettingUpdate::FullscreenCopyOnSelect(false),
        UiSettingUpdate::EditorPaddingX(2),
        UiSettingUpdate::AutocompleteMaxVisible(12),
        UiSettingUpdate::QuietStartup(QuietStartupSetting::Header),
        UiSettingUpdate::ShowHardwareCursor(true),
        UiSettingUpdate::MermaidMode(MermaidModeSetting::Final),
        UiSettingUpdate::TreeFilterMode(TreeFilterModeSetting::NoTools),
        UiSettingUpdate::DoubleEscapeAction(DoubleEscapeActionSetting::Fork),
        UiSettingUpdate::DefaultModel {
            provider: "anthropic".into(),
            model: "claude-sonnet-4-5".into(),
        },
    ] {
        manager.set_ui_setting(update).unwrap();
    }

    let updated = manager.load(&context);
    let eff = updated.effective();
    assert_eq!(eff.tui_mode, TuiModeSetting::Regular);
    assert_eq!(
        eff.fullscreen_exit_output,
        FullscreenExitOutputSetting::ResumeHint
    );
    assert_eq!(eff.fullscreen_scrollbar, FullscreenScrollbarSetting::Always);
    assert!(!eff.fullscreen_copy_on_select);
    assert_eq!(eff.editor_padding_x, 2);
    assert_eq!(eff.autocomplete_max_visible, 12);
    assert_eq!(eff.quiet_startup, QuietStartupSetting::Header);
    assert_eq!(eff.show_hardware_cursor, Some(true));
    assert_eq!(eff.markdown.mermaid, MermaidModeSetting::Final);
    assert_eq!(eff.tree_filter_mode, TreeFilterModeSetting::NoTools);
    assert_eq!(eff.double_escape_action, DoubleEscapeActionSetting::Fork);
    assert_eq!(eff.default_provider.as_deref(), Some("anthropic"));
    assert_eq!(eff.default_model.as_deref(), Some("claude-sonnet-4-5"));
}
