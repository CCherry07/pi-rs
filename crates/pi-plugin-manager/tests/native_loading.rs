use std::path::{Path, PathBuf};
use std::process::Command;

use pi_plugin::AgentHook;
use pi_plugin::native::NativePluginKind;
use pi_plugin_manager::loader::{NativePluginLoader, NativePluginLoaderOptions};

#[tokio::test]
async fn loads_both_native_kinds_including_session_hooks_and_constructs_fresh_instances() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/native-plugins");
    let target = tempfile::tempdir().unwrap();
    // Reuse Cargo's dependency cache across runs, outside the parent build's lock.
    // Resolving from the test executable also respects a custom Cargo target directory.
    let executable = std::env::current_exe().unwrap();
    let cache = executable
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .join("native-plugin-fixtures");
    let status = Command::new(env!("CARGO"))
        .args(["build", "--workspace", "--locked", "--quiet"])
        .arg("--manifest-path")
        .arg(fixture.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&cache)
        .status()
        .unwrap();
    assert!(status.success());

    // Only compiled artifacts are shared. Loading, manifests and reload mutations
    // keep using private copies so one run cannot contaminate the next.
    std::fs::create_dir_all(target.path().join("debug")).unwrap();
    for name in [
        "native_fixture_agent",
        "native_fixture_provider",
        "native_fixture_session",
    ] {
        std::fs::copy(
            dynamic_library(&cache, name),
            dynamic_library(target.path(), name),
        )
        .unwrap();
    }

    let agent_dir = target.path().join("agent-dir");
    let provider_package = agent_dir.join("plugins/native-fixture-provider/0.1.0");
    std::fs::create_dir_all(&provider_package).unwrap();
    std::fs::copy(
        dynamic_library(target.path(), "native_fixture_provider"),
        provider_package.join(dynamic_library_name("native_fixture_provider")),
    )
    .unwrap();
    let write_provider_manifest = |project_trusted| {
        std::fs::write(
            provider_package.join("pi-plugin.toml"),
            format!(
                r#"schema = 1
[plugin]
id = "native-fixture-provider"
version = "0.1.0"
kind = "provider"
artifact = "{}"

[options]
marker = "from-manifest"
expected_agent_dir = {}
expected_project_trusted = {}
"#,
                dynamic_library_name("native_fixture_provider"),
                serde_json::to_string(&agent_dir).unwrap(),
                project_trusted,
            ),
        )
        .unwrap();
    };
    write_provider_manifest(false);

    let mut options = NativePluginLoaderOptions::new(&fixture, &agent_dir);
    options.explicit_paths = [
        dynamic_library(target.path(), "native_fixture_agent"),
        dynamic_library(target.path(), "native_fixture_session"),
    ]
    .into_iter()
    .collect();
    let plugins = NativePluginLoader::new(options).discover().unwrap();
    assert!(!agent_dir.join("plugin-data").exists());
    assert!(!agent_dir.join("cache/plugins/runtime").exists());

    let descriptors = plugins.descriptors();
    assert_eq!(descriptors.len(), 3);
    assert_eq!(descriptors[0].kind, NativePluginKind::Plugin);
    assert_eq!(descriptors[1].kind, NativePluginKind::Plugin);
    assert_eq!(descriptors[2].kind, NativePluginKind::Provider);
    let default_context = pi_plugin::PrepareContext::new(
        pi_core::Environment::builder()
            .metadata("pi-rs.agent-dir", &agent_dir)
            .unwrap()
            .metadata("pi-rs.project-trusted", &false)
            .unwrap()
            .build(),
    );
    let plugin = plugins.plugin_factories()[0]
        .create(&default_context)
        .unwrap()
        .unwrap();
    assert_eq!(plugin.id().as_str(), "native-fixture-agent");
    assert!(plugin.hook_interests().contains(AgentHook::Input));
    assert!(!plugin.hook_interests().contains(AgentHook::Context));
    // Both families dispatch through the same native object and retain its state.
    use pi_plugin::{
        AgentPluginContext, BeforeAgentStartEvent, SessionIdentity, SessionPluginContext,
        SessionStartEvent, SessionStartReason,
    };
    plugin
        .session_start(
            &SessionPluginContext::unavailable_for_testing(
                plugin.id(),
                1,
                SessionIdentity {
                    id: "native-session".into(),
                    path: target.path().join("session.jsonl"),
                    parent_session_id: None,
                },
            ),
            &SessionStartEvent {
                reason: SessionStartReason::Startup,
                previous_session_file: None,
            },
        )
        .await
        .unwrap();
    let (_, signal) = pi_core::AbortHandle::new();
    let patch = plugin
        .before_agent_start(
            AgentPluginContext::unavailable_for_testing(plugin.id(), "native-run".into(), signal),
            BeforeAgentStartEvent {
                prompt_state: None,
                system_prompt: String::new(),
                input_messages: Vec::new(),
                active_tools: Vec::new(),
                provider_id: "test".into(),
                model_id: "test".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(patch.system_prompt.as_deref(), Some("started=true"));
    assert_eq!(
        plugins.provider_factories()[0]
            .create(&default_context)
            .unwrap()
            .unwrap()
            .id()
            .as_str(),
        "native-fixture-provider"
    );
    assert_eq!(
        plugins.plugin_factories()[1]
            .create(&default_context)
            .unwrap()
            .unwrap()
            .id()
            .as_str(),
        "native-fixture-session"
    );
    assert_eq!(
        plugins.plugin_factories()[0]
            .create(&default_context)
            .unwrap()
            .unwrap()
            .id()
            .as_str(),
        "native-fixture-agent"
    );

    // Native preparation gets the candidate workspace, host profile and trust via
    // Environment metadata even when the package and loader's original cwd are elsewhere.
    let workspace_dir = target.path().join("workspace");
    let workspace_meta = serde_json::json!({
        "schemaVersion": 1,
        "executionDir": workspace_dir,
        "primaryRootId": "primary",
        "roots": [
            {"id": "primary", "label": "Primary", "path": workspace_dir, "ownership": "external"},
            {"id": "shared", "label": "Shared", "path": target.path().join("shared"), "ownership": "external"},
        ]
    });
    let session_package = target.path().join("session-package");
    std::fs::create_dir_all(&session_package).unwrap();
    std::fs::copy(
        dynamic_library(target.path(), "native_fixture_session"),
        session_package.join(dynamic_library_name("native_fixture_session")),
    )
    .unwrap();
    for project_trusted in [false, true] {
        write_provider_manifest(project_trusted);
        std::fs::write(
            session_package.join("pi-plugin.toml"),
            format!(
                r#"schema = 1
[plugin]
id = "native-fixture-session"
version = "0.1.0"
kind = "plugin"
artifact = "{}"
[options]
expected_cwd = {}
expected_roots = "2"
expected_project_trusted = "{}"
"#,
                dynamic_library_name("native_fixture_session"),
                serde_json::to_string(&workspace_dir).unwrap(),
                project_trusted,
            ),
        )
        .unwrap();
        let mut options = NativePluginLoaderOptions::new(&fixture, &agent_dir);
        options.project_trusted = project_trusted;
        options.explicit_paths.push(session_package.clone());
        let plugins = NativePluginLoader::new(options).discover().unwrap();
        let mismatched = pi_plugin::PrepareContext::default();
        assert!(plugins.plugin_factories()[0].create(&mismatched).is_err());
        let candidate_context = pi_plugin::PrepareContext::new(
            pi_core::Environment::builder()
                .metadata("pi-rs.workspace", &workspace_meta)
                .unwrap()
                .metadata("pi-rs.agent-dir", &agent_dir)
                .unwrap()
                .metadata("pi-rs.project-trusted", &project_trusted)
                .unwrap()
                .build(),
        );
        for _ in 0..2 {
            assert!(
                plugins.plugin_factories()[0]
                    .create(&candidate_context)
                    .unwrap()
                    .is_some()
            );
            assert!(
                plugins.provider_factories()[0]
                    .create(&candidate_context)
                    .unwrap()
                    .is_some()
            );
        }
    }

    let reload_dir = target.path().join("reload-source");
    std::fs::create_dir_all(&reload_dir).unwrap();
    let reload_artifact = reload_dir.join(dynamic_library_name("mutable_fixture"));
    std::fs::copy(
        dynamic_library(target.path(), "native_fixture_agent"),
        &reload_artifact,
    )
    .unwrap();
    let reload_agent_dir = target.path().join("reload-agent-dir");
    let mut reload_options = NativePluginLoaderOptions::new(&fixture, &reload_agent_dir);
    reload_options.explicit_paths.push(reload_artifact.clone());
    let first_build = NativePluginLoader::new(reload_options.clone())
        .discover()
        .unwrap();
    assert_eq!(first_build.descriptors()[0].kind, NativePluginKind::Plugin);

    std::fs::copy(
        dynamic_library(target.path(), "native_fixture_session"),
        &reload_artifact,
    )
    .unwrap();
    let second_build = NativePluginLoader::new(reload_options).discover().unwrap();
    assert_eq!(second_build.descriptors()[0].kind, NativePluginKind::Plugin);
    assert_eq!(
        second_build.plugin_factories()[0]
            .create(&pi_plugin::PrepareContext::default())
            .unwrap()
            .unwrap()
            .id()
            .as_str(),
        "native-fixture-session"
    );
}

fn dynamic_library(target: &Path, crate_name: &str) -> PathBuf {
    target.join("debug").join(dynamic_library_name(crate_name))
}

fn dynamic_library_name(crate_name: &str) -> String {
    format!(
        "{}{}{}",
        std::env::consts::DLL_PREFIX,
        crate_name,
        std::env::consts::DLL_SUFFIX
    )
}
