use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::response::IntoResponse;
use pi::session::{
    self as pi_session, MultiSessionManager, PluginContextBinding, SessionGenerationFactory,
    SessionGenerationOverlay, SessionGenerationRequest,
};
use pi_core::ProviderId;
use pi_js_plugin::{
    JsGenerationRequest, JsPluginHost, JsProviderOAuthManifest, JsResourceDiscoverReason,
};
use pi_plugin::PresentationMode;
use pi_settings::SettingsManager;

use super::super::ProductSessionFactory;
use super::super::activation::prepare_native_packages;
use crate::read_stored_credential;
use crate::test_support::app_config;
use crate::{Config, ProjectTrustService};

#[derive(Default)]
struct RecordingJsHost {
    generation: AtomicUsize,
    requests: Mutex<Vec<JsGenerationRequest>>,
    retired: Mutex<Vec<String>>,
    provider_registrations: Mutex<Vec<pi_js_plugin::JsProviderRegistration>>,
    mcp_server_registrations: Mutex<Vec<pi_js_plugin::JsMcpServerRegistration>>,
    discovered_resources: Mutex<pi_js_plugin::JsDiscoveredResources>,
}

#[async_trait]
impl pi_js_plugin::JsCallbackDispatcher for RecordingJsHost {
    async fn invoke(
        &self,
        _invocation: pi_js_plugin::JsInvocation,
        _context: pi_js_plugin::PluginContextHandle,
    ) -> Result<serde_json::Value, pi_js_plugin::JsCallbackError> {
        Ok(serde_json::json!({ "action": "continue" }))
    }

    fn retire_generation(&self, generation_id: &str) {
        self.retired.lock().unwrap().push(generation_id.to_string());
    }
}

#[async_trait]
impl JsPluginHost for RecordingJsHost {
    async fn prepare_generation(
        &self,
        request: JsGenerationRequest,
    ) -> Result<pi_js_plugin::JsGenerationManifest, pi_js_plugin::JsCallbackError> {
        let mut mcp_server_registrations = self.mcp_server_registrations.lock().unwrap().clone();
        for mutation in &request.mcp_server_mutations {
            match mutation {
                pi_js_plugin::JsMcpServerMutation::Register {
                    extension_path,
                    name,
                    config,
                } => {
                    mcp_server_registrations.retain(|registration| {
                        registration.name != *name || registration.path != *extension_path
                    });
                    mcp_server_registrations.push(pi_js_plugin::JsMcpServerRegistration {
                        plugin_id: "reload-fixture".to_string(),
                        path: extension_path.clone(),
                        name: name.clone(),
                        config: config.clone(),
                    });
                }
                pi_js_plugin::JsMcpServerMutation::Unregister {
                    extension_path,
                    name,
                } => mcp_server_registrations.retain(|registration| {
                    registration.name != *name || registration.path != *extension_path
                }),
            }
        }
        self.requests.lock().unwrap().push(request);
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(pi_js_plugin::JsGenerationManifest {
            generation_id: format!("js-{generation}"),
            dynamic_hooks: false,
            agent_plugins: vec![pi_js_plugin::JsAgentPluginManifest {
                id: "reload-fixture".to_string(),
                tools: Vec::new(),
                commands: Vec::new(),
                hooks: vec![pi_js_plugin::JsHookManifest {
                    name: "input".to_string(),
                    callback_id: format!("input-{generation}"),
                }],
            }],
            provider_plugins: Vec::new(),
            provider_registrations: self.provider_registrations.lock().unwrap().clone(),
            mcp_server_registrations,
            session_plugins: Vec::new(),
            discovered_resources: self.discovered_resources.lock().unwrap().clone(),
            diagnostics: Vec::new(),
        })
    }
}

fn write_local_plugin_package(root: &Path) -> std::path::PathBuf {
    let package = root.join("local-plugin");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(package.join("plugin.dylib"), b"native plugin fixture").unwrap();
    std::fs::write(
        package.join("pi-plugin.toml"),
        r#"schema = 1

[plugin]
id = "local-plugin"
version = "1.0.0"
kind = "plugin"
artifact = "plugin.dylib"

[options]
command = "fixture-command"
"#,
    )
    .unwrap();
    package
}

fn native_only_config(cwd: &Path, agent_dir: &Path) -> Config {
    std::fs::create_dir_all(agent_dir).unwrap();
    let mut config = app_config(agent_dir, None);
    config.cwd = cwd.to_path_buf();
    config.features = crate::Features::none();
    config.load_mcp_config = false;
    config.trust_override = Some(true);
    config
}

fn has_mcp_manager(session: &pi_session::PiSession) -> bool {
    session
        .current()
        .catalog()
        .command_specs()
        .iter()
        .any(|command| command.name == "mcp")
}

async fn register_disabled_runtime_mcp(
    session: &pi_session::PiSession,
    extension: &Path,
    name: &str,
) {
    let context = session
        .current()
        .plugin_context(pi_plugin::PluginContextScope::Base);
    pi_js_plugin::execute_context_notification(
        &context,
        pi_js_plugin::ExtensionContextNotification::RegisterMcpServer {
            extension_path: extension.display().to_string(),
            name: name.to_string(),
            config: serde_json::json!({"command":"unused", "enabled":false}),
        },
    )
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !has_mcp_manager(session) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("runtime registration did not publish an MCP generation");
}

#[tokio::test]
async fn no_host_rejects_explicit_javascript_before_native_preparation() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let mut config = native_only_config(directory.path(), &agent_dir);
    config.discover_extensions = false;
    config.extensions.push("./explicit.ts".into());
    config
        .native_plugins
        .push(directory.path().join("missing-native-plugin"));
    let pi = crate::Pi::builder(config).build().unwrap();
    let error = pi
        .sessions()
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(agent_dir.join("session.jsonl")),
                directory.path(),
            )
            .unwrap(),
        )
        .await
        .err()
        .expect("missing JS host must fail");
    assert!(
        error
            .to_string()
            .contains("JavaScript extensions require a JavaScript host")
    );
    assert!(!agent_dir.join("session.jsonl").exists());
    pi.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn no_host_applies_project_trust_before_extension_preflight() {
    let directory = tempfile::tempdir().unwrap();
    let cwd = directory.path().join("project");
    let extensions = cwd.join(".pi/extensions");
    std::fs::create_dir_all(&extensions).unwrap();
    std::fs::write(extensions.join("test.ts"), "export default () => {}; ").unwrap();
    for trusted in [false, true] {
        let agent_dir = directory.path().join(format!("agent-{trusted}"));
        let mut config = native_only_config(&cwd, &agent_dir);
        config.trust_override = Some(trusted);
        let pi = crate::Pi::builder(config).build().unwrap();
        let result = pi
            .sessions()
            .create_session(
                crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                    crate::jsonl_session_options(agent_dir.join("session.jsonl")),
                    &cwd,
                )
                .unwrap(),
            )
            .await;
        if trusted {
            assert!(
                result
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("JavaScript extensions require")
            );
        } else {
            assert!(
                result.is_ok(),
                "untrusted extensions must not require a JS host"
            );
        }
        pi.sessions().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn no_host_uses_effective_extension_settings_without_installing() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let config = native_only_config(directory.path(), &agent_dir);
    std::fs::create_dir_all(agent_dir.join("extensions")).unwrap();
    std::fs::write(
        agent_dir.join("extensions/test.ts"),
        "export default () => {}; ",
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        r#"{"extensions":["-extensions/test.ts"]}"#,
    )
    .unwrap();
    let pi = crate::Pi::builder(config).build().unwrap();
    let result = pi
        .sessions()
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(agent_dir.join("session.jsonl")),
                directory.path(),
            )
            .unwrap(),
        )
        .await;
    assert!(
        result.is_ok(),
        "effective disabled extension should need no host: {:?}",
        result.err()
    );
    pi.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn no_host_failed_reload_keeps_the_previous_generation() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let pi = crate::Pi::builder(native_only_config(directory.path(), &agent_dir))
        .build()
        .unwrap();
    let session = pi
        .sessions()
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(agent_dir.join("session.jsonl")),
                directory.path(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let previous = session.current();
    std::fs::create_dir_all(agent_dir.join("extensions")).unwrap();
    std::fs::write(
        agent_dir.join("extensions/new.ts"),
        "export default () => {}; ",
    )
    .unwrap();
    assert!(
        session
            .reload()
            .await
            .unwrap_err()
            .to_string()
            .contains("JavaScript extensions require")
    );
    assert!(Arc::ptr_eq(&previous, &session.current()));
    assert!(!session.session_file().unwrap().exists());
    pi.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn shared_factory_binds_plugin_context_to_each_managed_session() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let first_cwd = directory.path().join("first");
    let second_cwd = directory.path().join("second");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&first_cwd).unwrap();
    std::fs::create_dir_all(&second_cwd).unwrap();
    let mut config = app_config(&agent_dir, None);
    config.trust_override = Some(true);
    let (trust, _) = ProjectTrustService::new(
        &agent_dir,
        Some(true),
        false,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let binding = PluginContextBinding::new();
    let factory = ProductSessionFactory::new(config, trust, SettingsManager::new(&agent_dir))
        .with_plugin_context(PresentationMode::Tui, binding);
    let sessions = pi_session::MultiSessionManager::new(factory);
    let first = sessions
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(agent_dir.join("first.jsonl")),
                &first_cwd,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let second = sessions
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(agent_dir.join("second.jsonl")),
                &second_cwd,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let first_id = first.id();
    let second_id = second.id();

    let context = pi_plugin::CommandContextParts::new(
        first
            .current()
            .plugin_context(pi_plugin::PluginContextScope::Command),
    );
    let replacement = context
        .session
        .create(pi_plugin::NewSessionOptions::default())
        .await
        .unwrap();
    let pi_plugin::SessionReplacement::Replaced(replacement) = replacement else {
        panic!("new session should replace the first managed handle");
    };

    assert_ne!(first.id(), first_id);
    assert_eq!(replacement.session.id().unwrap(), first.id());
    assert_eq!(second.id(), second_id);
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn trusted_project_packages_prepare_transactionally_before_runtime_loading() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    let agent_dir = root.path().join("agent");
    let package = write_local_plugin_package(root.path());
    std::fs::create_dir_all(project.join(".pi")).unwrap();
    std::fs::write(
        project.join(".pi/plugins.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema": 1,
            "plugins": [{
                "id": "local-plugin",
                "source": package.display().to_string(),
                "version": "*",
                "options": {"command": "project-command"}
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let mut config = app_config(&agent_dir, None);
    config.cwd = project.clone();
    let activation = project.join(".pi/plugins/installed/0000-local-plugin");
    let lock_path = project.join(".pi/plugins.lock");

    {
        let prepared = prepare_native_packages(&config.cwd, &config.agent_dir, true)
            .await
            .unwrap();
        assert!(activation.join("plugin.dylib").is_file());
        assert!(lock_path.is_file());
        let manifest = std::fs::read_to_string(activation.join("pi-plugin.toml")).unwrap();
        assert!(manifest.contains("command = \"project-command\""));
        drop(prepared);
    }
    assert!(!activation.exists());
    assert!(!lock_path.exists());

    for reconciliation in prepare_native_packages(&config.cwd, &config.agent_dir, true)
        .await
        .unwrap()
    {
        reconciliation.commit();
    }
    assert!(activation.join("plugin.dylib").is_file());
    let lock: serde_json::Value =
        serde_json::from_slice(&std::fs::read(lock_path).unwrap()).unwrap();
    assert!(lock["intent_sha256"].as_str().is_some());
}

#[tokio::test]
async fn untrusted_project_package_intent_is_not_reconciled() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    let agent_dir = root.path().join("agent");
    let package = write_local_plugin_package(root.path());
    std::fs::create_dir_all(project.join(".pi")).unwrap();
    std::fs::write(
        project.join(".pi/plugins.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema": 1,
            "plugins": [{
                "id": "local-plugin",
                "source": package.display().to_string(),
                "version": "*",
                "options": {}
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let mut config = app_config(&agent_dir, None);
    config.cwd = project.clone();

    for reconciliation in prepare_native_packages(&config.cwd, &config.agent_dir, false)
        .await
        .unwrap()
    {
        reconciliation.commit();
    }

    assert!(!project.join(".pi/plugins.lock").exists());
    assert!(!project.join(".pi/plugins/installed").exists());
}

#[tokio::test]
async fn product_factory_defers_dynamic_provider_commit_until_session_activation() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let project = directory.path().join("project");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let host = Arc::new(RecordingJsHost::default());
    host.provider_registrations
        .lock()
        .unwrap()
        .push(pi_js_plugin::JsProviderRegistration {
            plugin_id: "js:0:provider.ts".to_string(),
            path: "/provider.ts".to_string(),
            name: "activation-provider".to_string(),
            config: serde_json::json!({
                "baseUrl": "https://activation.example/v1",
                "apiKey": "test-key",
                "api": "openai-responses",
                "models": [{ "id": "activation-model" }]
            }),
            stream_simple_callback_id: None,
            refresh_models_callback_id: None,
            oauth: None,
        });
    let mut config = app_config(&agent_dir, None);
    config.cwd = project.clone();
    config.trust_override = Some(true);
    config.discover_extensions = false;
    config.load_mcp_config = false;
    let (trust, _) = ProjectTrustService::new(
        &agent_dir,
        Some(true),
        false,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let factory = ProductSessionFactory::new(config, trust, SettingsManager::new(&agent_dir))
        .with_plugin_context(PresentationMode::Tui, PluginContextBinding::new())
        .with_js_plugin_host(host);
    let session_path = agent_dir.join("activation.jsonl");
    let prepared = factory
        .prepare_generation(SessionGenerationRequest {
            storage_key: Some(
                pi_session_jsonl::comparable_path(&session_path)
                    .to_string_lossy()
                    .into_owned(),
            ),
            session_file: Some(session_path.clone()),
            runtime_scope: pi_session::LiveRuntimeScopeId::new(),
            reason: pi_session::SessionStartReason::Startup,
            generation_overlay: SessionGenerationOverlay::default(),
            initial_state: None,
            reload_model: None,
            reload_registered_tools: None,
            restored_configuration: None,
            header_metadata: None,
            header_wire_fields: std::collections::BTreeMap::from([(
                crate::WORKSPACE_WIRE_CWD_KEY.to_string(),
                pi_workspace::encode_wire_cwd(&project).unwrap(),
            )]),
        })
        .await
        .unwrap();

    assert!(
        !factory
            .dynamic_providers
            .candidate(&[])
            .unwrap()
            .provider_configs()
            .any(|(provider, _)| provider.as_str() == "activation-provider")
    );
    drop(prepared);

    let manager = MultiSessionManager::new(factory.clone());
    let session = manager
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(&session_path),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    assert!(
        session
            .current()
            .catalog()
            .has_provider(&ProviderId::new("activation-provider"))
    );
    assert!(
        factory
            .dynamic_providers
            .candidate(&[])
            .unwrap()
            .provider_configs()
            .any(|(provider, _)| provider.as_str() == "activation-provider")
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_extension_mcp_retires_the_prepared_javascript_generation() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let project = directory.path().join("project");
    let extension = directory.path().join("extension.ts");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(&extension, "export default function () {}\n").unwrap();

    let host = Arc::new(RecordingJsHost::default());
    host.mcp_server_registrations
        .lock()
        .unwrap()
        .push(pi_js_plugin::JsMcpServerRegistration {
            plugin_id: "reload-fixture".to_string(),
            path: extension.display().to_string(),
            name: "invalid-extension".to_string(),
            config: serde_json::json!({"url":"not-an-http-url"}),
        });
    let mut config = native_only_config(&project, &agent_dir);
    config.discover_extensions = false;
    config.extensions.push(extension.display().to_string());
    let (trust, _) = ProjectTrustService::new(
        &agent_dir,
        Some(true),
        false,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let factory = ProductSessionFactory::new(config, trust, SettingsManager::new(&agent_dir))
        .with_plugin_context(PresentationMode::Tui, PluginContextBinding::new())
        .with_js_plugin_host(host.clone());
    let manager = MultiSessionManager::new(factory);
    let error = manager
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(agent_dir.join("invalid-extension-mcp.jsonl")),
                &project,
            )
            .unwrap(),
        )
        .await
        .err()
        .expect("invalid extension MCP must reject generation preparation");

    assert!(
        error
            .to_string()
            .contains("expected an absolute http(s) URL"),
        "{error}"
    );
    assert_eq!(*host.retired.lock().unwrap(), ["js-1"]);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn extension_mcp_is_generation_local_and_survives_configured_mcp_disable() {
    let cleaned_up = Arc::new(tokio::sync::Notify::new());
    let cleanup_signal = cleaned_up.clone();
    let app = axum::Router::new().route(
        "/mcp",
        axum::routing::post(
            |axum::Json(request): axum::Json<serde_json::Value>| async move {
                if request["id"].is_null() {
                    return axum::http::StatusCode::ACCEPTED.into_response();
                }
                let result = match request["method"].as_str() {
                    Some("initialize") => serde_json::json!({
                        "protocolVersion":"2025-03-26",
                        "capabilities":{"tools":{}},
                        "serverInfo":{"name":"extension-fixture","version":"1"}
                    }),
                    Some("tools/list") => serde_json::json!({"tools":[{
                        "name":"echo",
                        "description":"Echo extension input",
                        "inputSchema":{"type":"object"}
                    }]}),
                    _ => {
                        return axum::Json(serde_json::json!({
                            "jsonrpc":"2.0",
                            "id":request["id"],
                            "error":{"code":-32601,"message":"unsupported"}
                        }))
                        .into_response();
                    }
                };
                let initialize = request["method"] == "initialize";
                let mut response = axum::Json(serde_json::json!({
                    "jsonrpc":"2.0",
                    "id":request["id"],
                    "result":result
                }))
                .into_response();
                if initialize {
                    response.headers_mut().insert(
                        "mcp-session-id",
                        axum::http::HeaderValue::from_static("extension-session"),
                    );
                }
                response
            },
        )
        .delete(move || async move {
            cleanup_signal.notify_one();
            axum::http::StatusCode::OK
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let project = directory.path().join("project");
    let extension = directory.path().join("extension.ts");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(&extension, "export default function () {}\n").unwrap();
    // This malformed configured file proves --no-mcp-style loading is not re-enabled merely
    // because an explicit extension contributes a generation-local MCP server.
    std::fs::write(agent_dir.join("mcp.json"), "malformed").unwrap();

    let host = Arc::new(RecordingJsHost::default());
    host.mcp_server_registrations
        .lock()
        .unwrap()
        .push(pi_js_plugin::JsMcpServerRegistration {
            plugin_id: "reload-fixture".to_string(),
            path: extension.display().to_string(),
            name: "extension-fixture".to_string(),
            config: serde_json::json!({"url":url, "exposure":"direct"}),
        });
    let mut config = native_only_config(&project, &agent_dir);
    config.discover_extensions = false;
    config.extensions.push(extension.display().to_string());
    let (trust, _) = ProjectTrustService::new(
        &agent_dir,
        Some(true),
        false,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let factory = ProductSessionFactory::new(config, trust, SettingsManager::new(&agent_dir))
        .with_plugin_context(PresentationMode::Tui, PluginContextBinding::new())
        .with_js_plugin_host(host.clone());
    let manager = MultiSessionManager::new(factory);
    let session = manager
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(agent_dir.join("extension-mcp.jsonl")),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    assert!(
        session
            .current()
            .catalog()
            .command_specs()
            .iter()
            .any(|command| command.name == "mcp")
    );
    assert!(
        session
            .current()
            .catalog()
            .tool_specs()
            .iter()
            .any(|tool| tool.name == "mcp__extension_fixture__echo"),
        "extension MCP tools must be executable generation contributions"
    );

    host.mcp_server_registrations.lock().unwrap().clear();
    session.reload().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), cleaned_up.notified())
        .await
        .expect("removed extension MCP connection was not cleaned up");
    assert!(
        session
            .current()
            .catalog()
            .command_specs()
            .iter()
            .all(|command| command.name != "mcp"),
        "removing the extension registration must remove its generation-local manager"
    );
    manager.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn runtime_extension_mcp_mutations_publish_through_whole_generation_reload() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let project = directory.path().join("project");
    let extension = directory.path().join("extension.ts");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(&extension, "export default function () {}\n").unwrap();

    let host = Arc::new(RecordingJsHost::default());
    let mut config = native_only_config(&project, &agent_dir);
    config.discover_extensions = false;
    config.extensions.push(extension.display().to_string());
    let (trust, _) = ProjectTrustService::new(
        &agent_dir,
        Some(true),
        false,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let factory = ProductSessionFactory::new(config, trust, SettingsManager::new(&agent_dir))
        .with_plugin_context(PresentationMode::Tui, PluginContextBinding::new())
        .with_js_plugin_host(host.clone());
    let manager = MultiSessionManager::new(factory);
    let session = manager
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(agent_dir.join("runtime-extension-mcp.jsonl")),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        session
            .current()
            .catalog()
            .command_specs()
            .iter()
            .all(|command| command.name != "mcp")
    );

    let context = session
        .current()
        .plugin_context(pi_plugin::PluginContextScope::Base);
    pi_js_plugin::execute_context_notification(
        &context,
        pi_js_plugin::ExtensionContextNotification::RegisterMcpServer {
            extension_path: extension.display().to_string(),
            name: "late".to_string(),
            config: serde_json::json!({"command":"unused", "enabled":false}),
        },
    )
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if session
                .current()
                .catalog()
                .command_specs()
                .iter()
                .any(|command| command.name == "mcp")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("runtime registration did not publish an MCP generation");

    session.reload().await.unwrap();
    assert!(
        session
            .current()
            .catalog()
            .command_specs()
            .iter()
            .any(|command| command.name == "mcp"),
        "runtime registration must survive an ordinary reload in the same live scope"
    );
    let sibling = manager
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(agent_dir.join("runtime-extension-mcp-sibling.jsonl")),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        !has_mcp_manager(&sibling),
        "runtime registration must remain local to its live session scope"
    );

    register_disabled_runtime_mcp(&sibling, &extension, "fresh-transitions").await;
    sibling
        .replace_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(agent_dir.join("runtime-extension-mcp-new.jsonl")),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        !has_mcp_manager(&sibling),
        "new-session replacement must not import the prior live scope's runtime MCP overlay"
    );

    let resume_path = agent_dir.join("runtime-extension-mcp-resume.jsonl");
    let resume_store = pi_session_jsonl::create_jsonl(
        &resume_path,
        crate::SessionHeaderWorkspaceExt::with_cwd(
            pi_session::SessionHeader::new("resume-target"),
            &project,
        )
        .unwrap(),
    )
    .unwrap();
    let fork_point = resume_store
        .append_message(pi_core::Message::User(pi_core::UserMessage::text(
            "resume and fork boundary",
            1,
        )))
        .unwrap();
    register_disabled_runtime_mcp(&sibling, &extension, "fresh-transitions").await;
    sibling.resume_session(&resume_path).await.unwrap();
    assert!(
        !has_mcp_manager(&sibling),
        "resume replacement must not import the prior live scope's runtime MCP overlay"
    );

    register_disabled_runtime_mcp(&sibling, &extension, "fresh-transitions").await;
    sibling
        .fork_session(fork_point, pi_session::ForkPosition::At)
        .await
        .unwrap();
    assert!(
        !has_mcp_manager(&sibling),
        "fork replacement must not import the prior live scope's runtime MCP overlay"
    );

    let context = session
        .current()
        .plugin_context(pi_plugin::PluginContextScope::Base);
    pi_js_plugin::execute_context_notification(
        &context,
        pi_js_plugin::ExtensionContextNotification::UnregisterMcpServer {
            extension_path: extension.display().to_string(),
            name: "late".to_string(),
        },
    )
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if session
                .current()
                .catalog()
                .command_specs()
                .iter()
                .all(|command| command.name != "mcp")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("runtime removal did not publish an MCP generation");

    {
        let requests = host.requests.lock().unwrap();
        assert!(requests.iter().any(|request| request.mcp_servers_changed
            && matches!(
                request.mcp_server_mutations.as_slice(),
                [pi_js_plugin::JsMcpServerMutation::Register { name, .. }] if name == "late"
            )));
        assert!(requests.iter().any(|request| !request.mcp_servers_changed
            && matches!(
                request.mcp_server_mutations.as_slice(),
                [pi_js_plugin::JsMcpServerMutation::Register { name, .. }] if name == "late"
            )));
        assert!(requests.iter().any(|request| request.mcp_servers_changed
            && matches!(
                request.mcp_server_mutations.as_slice(),
                [pi_js_plugin::JsMcpServerMutation::Unregister { name, .. }] if name == "late"
            )));
    }
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_runtime_extension_mcp_mutation_preserves_generation_and_is_not_replayed() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let project = directory.path().join("project");
    let extension = directory.path().join("extension.ts");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(&extension, "export default function () {}\n").unwrap();

    let host = Arc::new(RecordingJsHost::default());
    let mut config = native_only_config(&project, &agent_dir);
    config.discover_extensions = false;
    config.extensions.push(extension.display().to_string());
    let (trust, _) = ProjectTrustService::new(
        &agent_dir,
        Some(true),
        false,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let factory = ProductSessionFactory::new(config, trust, SettingsManager::new(&agent_dir))
        .with_plugin_context(PresentationMode::Tui, PluginContextBinding::new())
        .with_js_plugin_host(host.clone());
    let manager = MultiSessionManager::new(factory);
    let session = manager
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(agent_dir.join("invalid-runtime-extension-mcp.jsonl")),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let original = session.current();
    let context = original.plugin_context(pi_plugin::PluginContextScope::Base);
    pi_js_plugin::execute_context_notification(
        &context,
        pi_js_plugin::ExtensionContextNotification::RegisterMcpServer {
            extension_path: extension.display().to_string(),
            name: "invalid".to_string(),
            config: serde_json::json!({"url":"not-an-absolute-url"}),
        },
    )
    .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if host
                .retired
                .lock()
                .unwrap()
                .iter()
                .any(|generation| generation == "js-2")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("invalid runtime MCP candidate was not retired");
    assert!(Arc::ptr_eq(&original, &session.current()));
    assert!(
        session
            .current()
            .catalog()
            .command_specs()
            .iter()
            .all(|command| command.name != "mcp")
    );

    session.reload().await.unwrap();
    {
        let requests = host.requests.lock().unwrap();
        assert!(
            requests
                .last()
                .is_some_and(|request| request.mcp_server_mutations.is_empty())
        );
    }
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn whole_session_reload_prepares_a_fresh_javascript_generation() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let project = directory.path().join("project");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let package_source = "npm:@narumitw/pi-lsp@0.49.5";
    let package = agent_dir.join("npm/node_modules/@narumitw/pi-lsp");
    let extension = package.join("dist/index.ts");
    std::fs::create_dir_all(extension.parent().unwrap()).unwrap();
    std::fs::write(&extension, "export default function () {}\n").unwrap();
    std::fs::write(
        package.join("package.json"),
        r#"{
          "name": "@narumitw/pi-lsp",
          "version": "0.49.5",
          "pi": {"extensions": ["./dist/index.ts"]}
        }"#,
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        format!(r#"{{"packages":["{package_source}"]}}"#),
    )
    .unwrap();
    let mut config = app_config(&agent_dir, None);
    config.cwd = project.clone();
    config.session_path = agent_dir.join("reload.jsonl");
    config.trust_override = Some(true);
    let (trust, _) = ProjectTrustService::new(
        &agent_dir,
        Some(true),
        false,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let host = Arc::new(RecordingJsHost::default());
    let factory =
        ProductSessionFactory::new(config.clone(), trust, SettingsManager::new(&agent_dir))
            .with_plugin_context(PresentationMode::Tui, PluginContextBinding::new())
            .with_js_plugin_host(host.clone());
    let manager = MultiSessionManager::new(factory);
    let session = manager
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(&config.session_path),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        session.current().runtime_inventory().js_extensions(),
        [package_source]
    );

    session.reload().await.unwrap();
    assert_eq!(
        session.current().runtime_inventory().js_extensions(),
        [package_source]
    );
    assert_eq!(*host.retired.lock().unwrap(), ["js-1"]);
    manager.shutdown().await.unwrap();

    assert_eq!(host.generation.load(Ordering::SeqCst), 2);
    let requests = host.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| request.mode == PresentationMode::Tui)
    );
    assert!(requests.iter().all(|request| request.project_trusted));
    assert!(
        requests
            .iter()
            .all(|request| request.agent_dir == agent_dir.display().to_string())
    );
    assert!(
        requests
            .iter()
            .all(|request| request.extension_paths == [extension.display().to_string()])
    );
    drop(requests);
    drop(session);
    drop(manager);
    assert_eq!(*host.retired.lock().unwrap(), ["js-1", "js-2"]);
}

#[tokio::test]
async fn resources_discover_paths_load_skills_and_prompts_on_startup_and_reload() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let project = directory.path().join("project");
    let discovered_skills = directory.path().join("ext-skills/demo-skill");
    let discovered_prompts = directory.path().join("ext-prompts");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&discovered_skills).unwrap();
    std::fs::create_dir_all(&discovered_prompts).unwrap();
    std::fs::write(
        discovered_skills.join("SKILL.md"),
        "---\nname: discovered-skill\ndescription: Skill from resources_discover\n---\nInstructions.\n",
    )
    .unwrap();
    std::fs::write(
        discovered_prompts.join("discovered-prompt.md"),
        "---\ndescription: Prompt from resources_discover\n---\nRun discovered check.\n",
    )
    .unwrap();

    let mut config = app_config(&agent_dir, None);
    config.cwd = project.clone();
    config.session_path = agent_dir.join("discover.jsonl");
    config.trust_override = Some(true);
    let (trust, _) = ProjectTrustService::new(
        &agent_dir,
        Some(true),
        false,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let discovered_theme = project.join("ext-themes/ocean.json");
    let host = Arc::new(RecordingJsHost::default());
    *host.discovered_resources.lock().unwrap() = pi_js_plugin::JsDiscoveredResources {
        skill_paths: vec![discovered_skills.display().to_string()],
        prompt_paths: vec![discovered_prompts.display().to_string()],
        theme_paths: vec![discovered_theme.display().to_string()],
    };
    let factory =
        ProductSessionFactory::new(config.clone(), trust, SettingsManager::new(&agent_dir))
            .with_plugin_context(PresentationMode::Tui, PluginContextBinding::new())
            .with_js_plugin_host(host.clone());
    let manager = MultiSessionManager::new(factory);
    let session = manager
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(&config.session_path),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let commands = session
        .current()
        .catalog()
        .command_specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect::<Vec<_>>();
    assert!(commands.iter().any(|name| name == "skill:discovered-skill"));
    assert!(commands.iter().any(|name| name == "discovered-prompt"));
    assert!(
        session
            .current()
            .runtime_inventory()
            .theme_paths()
            .contains(&discovered_theme.display().to_string())
    );

    session.reload().await.unwrap();
    {
        let requests = host.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].reason, JsResourceDiscoverReason::Startup);
        assert_eq!(requests[1].reason, JsResourceDiscoverReason::Reload);
    }
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn custom_stream_provider_without_base_url_and_oauth_refresh_run_through_session() {
    #[derive(Default)]
    struct CustomStreamHost {
        refresh_calls: Mutex<usize>,
        captured_api_keys: Mutex<Vec<Option<String>>>,
    }

    #[async_trait]
    impl pi_js_plugin::JsCallbackDispatcher for CustomStreamHost {
        async fn invoke(
            &self,
            invocation: pi_js_plugin::JsInvocation,
            _context: pi_js_plugin::PluginContextHandle,
        ) -> Result<serde_json::Value, pi_js_plugin::JsCallbackError> {
            match invocation.callback_id.as_str() {
                "oauth-refresh" => {
                    *self.refresh_calls.lock().unwrap() += 1;
                    Ok(serde_json::json!({
                        "access": "fresh-access",
                        "refresh": "refresh-2",
                        "expires": (pi_utils::time::unix_timestamp_ms_u64() + 3_600_000) as f64,
                        "tenant": "acme"
                    }))
                }
                "oauth-api-key" => {
                    let access = invocation.payload["credentials"]["access"]
                        .as_str()
                        .unwrap_or_default();
                    let tenant = invocation.payload["credentials"]["tenant"]
                        .as_str()
                        .unwrap_or_default();
                    Ok(serde_json::json!(format!("bearer-{access}:{tenant}")))
                }
                _ => Ok(serde_json::json!({ "action": "continue" })),
            }
        }

        async fn invoke_provider_stream(
            &self,
            invocation: pi_js_plugin::JsInvocation,
            _context: pi_js_plugin::PluginContextHandle,
            sink: pi_js_plugin::JsProviderStreamSink,
        ) -> Result<serde_json::Value, pi_js_plugin::JsCallbackError> {
            let key = invocation.payload["options"]["apiKey"]
                .as_str()
                .map(str::to_string);
            self.captured_api_keys.lock().unwrap().push(key);
            sink(Ok(pi_core::StreamEvent::Start {
                metadata: pi_core::ResponseMetadata {
                    provider_thinking_level: None,
                    provider: ProviderId::new("custom-oauth"),
                    model: pi_core::ModelId::new("custom-1"),
                    api: "custom-wire".to_string(),
                    timestamp_ms: 1,
                    response_model: None,
                    response_id: None,
                    diagnostics: None,
                    deferred: None,
                    raw_stop_reason: None,
                    end_turn: None,
                },
            }));
            sink(Ok(pi_core::StreamEvent::TextStart { content_index: 0 }));
            sink(Ok(pi_core::StreamEvent::TextDelta {
                content_index: 0,
                delta: "custom stream reply".to_string(),
            }));
            sink(Ok(pi_core::StreamEvent::TextEnd {
                content_index: 0,
                text_signature: None,
            }));
            sink(Ok(pi_core::StreamEvent::Done {
                reason: pi_core::StopReason::Stop,
                usage: pi_core::Usage::default(),
            }));
            Ok(serde_json::Value::Null)
        }
    }

    #[async_trait]
    impl JsPluginHost for CustomStreamHost {
        async fn prepare_generation(
            &self,
            _request: JsGenerationRequest,
        ) -> Result<pi_js_plugin::JsGenerationManifest, pi_js_plugin::JsCallbackError> {
            Ok(pi_js_plugin::JsGenerationManifest {
                generation_id: "js-custom-1".to_string(),
                dynamic_hooks: false,
                agent_plugins: Vec::new(),
                provider_plugins: Vec::new(),
                provider_registrations: vec![pi_js_plugin::JsProviderRegistration {
                    plugin_id: "js:0:custom.ts".to_string(),
                    path: "/custom.ts".to_string(),
                    name: "custom-oauth".to_string(),
                    config: serde_json::json!({
                        "name": "Custom OAuth Provider",
                        "api": "custom-wire",
                        "models": [{ "id": "custom-1", "name": "Custom One" }]
                    }),
                    stream_simple_callback_id: Some("custom-stream".to_string()),
                    refresh_models_callback_id: None,
                    oauth: Some(JsProviderOAuthManifest {
                        display_name: Some("Custom OAuth".to_string()),
                        login_callback_id: None,
                        refresh_token_callback_id: Some("oauth-refresh".to_string()),
                        get_api_key_callback_id: Some("oauth-api-key".to_string()),
                        modify_models_callback_id: None,
                        is_subscription: true,
                        uses_callback_server: false,
                    }),
                }],
                mcp_server_registrations: Vec::new(),
                session_plugins: Vec::new(),
                discovered_resources: Default::default(),
                diagnostics: Vec::new(),
            })
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let project = directory.path().join("project");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        agent_dir.join("auth.json"),
        serde_json::json!({
            "custom-oauth": {
                "type": "oauth",
                "access": "expired-access",
                "refresh": "refresh-1",
                "expires": 1.0,
                "tenant": "acme"
            }
        })
        .to_string(),
    )
    .unwrap();

    let mut config = app_config(&agent_dir, None);
    config.cwd = project.clone();
    config.session_path = agent_dir.join("custom.jsonl");
    config.trust_override = Some(true);
    config.requested_provider = Some("custom-oauth".to_string());
    config.model = Some("custom-1".to_string());
    let (trust, _) = ProjectTrustService::new(
        &agent_dir,
        Some(true),
        false,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let host = Arc::new(CustomStreamHost::default());
    let factory =
        ProductSessionFactory::new(config.clone(), trust, SettingsManager::new(&agent_dir))
            .with_plugin_context(PresentationMode::Tui, PluginContextBinding::new())
            .with_js_plugin_host(host.clone());
    let manager = MultiSessionManager::new(factory);
    let session = manager
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(&config.session_path),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let plugin_ctx = session
        .current()
        .plugin_context(pi_plugin::PluginContextScope::Base);
    let is_oauth = pi_js_plugin::execute_context_query(
        &plugin_ctx,
        pi_js_plugin::ExtensionContextQuery::IsUsingOAuth {
            provider: "custom-oauth".to_string(),
        },
    )
    .unwrap();
    assert_eq!(is_oauth, serde_json::json!(true));
    let api_key = pi_js_plugin::execute_context_request(
        &plugin_ctx,
        pi_js_plugin::ExtensionContextRequest::GetApiKeyForProvider {
            provider: "custom-oauth".to_string(),
        },
    )
    .await
    .unwrap();
    assert_eq!(api_key.value, serde_json::json!("bearer-fresh-access:acme"));

    session.current().prompt("hello custom").await.unwrap();
    let messages = session.current().history().load().unwrap();
    let assistant_text = serde_json::to_string(&messages.messages()).unwrap();
    assert!(assistant_text.contains("custom stream reply"));
    assert_eq!(*host.refresh_calls.lock().unwrap(), 1);
    assert_eq!(
        host.captured_api_keys.lock().unwrap().as_slice(),
        &[Some("bearer-fresh-access:acme".to_string())]
    );

    let updated = read_stored_credential(&agent_dir, "custom-oauth")
        .unwrap()
        .unwrap();
    assert_eq!(updated.secret(), Some("fresh-access"));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn js_generation_request_receives_effective_trust_gated_settings() {
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    let project = dir.path().join("project");
    let extension = agent_dir.join("extensions/settings-probe.ts");
    std::fs::create_dir_all(extension.parent().unwrap()).unwrap();
    std::fs::create_dir_all(project.join(".pi")).unwrap();
    std::fs::write(&extension, "export default function () {}").unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({
            "theme": "dark",
            "compaction": { "enabled": true, "reserveTokens": 12000 }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        project.join(".pi/settings.json"),
        serde_json::json!({
            "compaction": { "reserveTokens": 4096 }
        })
        .to_string(),
    )
    .unwrap();

    for (trusted, expected_reserve) in [(true, 4096), (false, 12000)] {
        let mut config = app_config(&agent_dir, None);
        config.cwd = project.clone();
        config.session_path = agent_dir.join(format!("settings-{trusted}.jsonl"));
        config.trust_override = Some(trusted);
        let (trust, _) = ProjectTrustService::new(
            &agent_dir,
            Some(trusted),
            false,
            pi_settings::DefaultProjectTrust::Ask,
        )
        .unwrap();
        let host = Arc::new(RecordingJsHost::default());
        let factory =
            ProductSessionFactory::new(config.clone(), trust, SettingsManager::new(&agent_dir))
                .with_plugin_context(PresentationMode::Tui, PluginContextBinding::new())
                .with_js_plugin_host(host.clone());
        let manager = MultiSessionManager::new(factory);
        let _session = manager
            .create_session(
                crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                    crate::jsonl_session_options(&config.session_path),
                    &project,
                )
                .unwrap(),
            )
            .await
            .unwrap();

        {
            let requests = host.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].settings["theme"], "dark");
            assert_eq!(
                requests[0].settings["compaction"]["reserveTokens"],
                expected_reserve
            );
        }
        manager.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn isolated_subagent_sessions_do_not_inherit_tui_presentation_or_ui_bridge() {
    struct DummyUiBridge;
    impl pi_session::PluginUiBridge for DummyUiBridge {}

    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let project = directory.path().join("project");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&project).unwrap();

    let mut config = app_config(&agent_dir, None);
    config.cwd = project.clone();
    config.session_path = agent_dir.join("parent.jsonl");
    config.trust_override = Some(true);
    let (trust, _) = ProjectTrustService::new(
        &agent_dir,
        Some(true),
        false,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let host = Arc::new(RecordingJsHost::default());
    let factory =
        ProductSessionFactory::new(config.clone(), trust, SettingsManager::new(&agent_dir))
            .with_plugin_context(PresentationMode::Tui, PluginContextBinding::new())
            .with_plugin_ui_bridge(Arc::new(DummyUiBridge))
            .with_js_plugin_host(host.clone());
    let manager = MultiSessionManager::new(factory);
    let parent = manager
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(&config.session_path),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let child = manager
        .create_session(pi_session::CreateSessionOptions {
            generation_overlay: pi_session::SessionGenerationOverlay::new()
                .with_execution_origin(pi_plugin::SessionExecutionOrigin::Subagent),
            ..crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(agent_dir.join("child.jsonl")),
                &project,
            )
            .unwrap()
        })
        .await
        .unwrap();

    let parent_ui = parent
        .current()
        .plugin_context(pi_plugin::PluginContextScope::Command);
    assert_eq!(
        parent_ui.access_for_adapter().unwrap().mode().unwrap(),
        PresentationMode::Tui
    );
    assert!(parent_ui.access_for_adapter().unwrap().has_ui().unwrap());

    let child_ui = child
        .current()
        .plugin_context(pi_plugin::PluginContextScope::Command);
    assert_eq!(
        child_ui.access_for_adapter().unwrap().mode().unwrap(),
        PresentationMode::Print
    );
    assert!(!child_ui.access_for_adapter().unwrap().has_ui().unwrap());

    {
        let requests = host.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].mode, PresentationMode::Tui);
        assert_eq!(requests[1].mode, PresentationMode::Print);
    }

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn prompt_template_discovery_overrides_cli_flags_and_cross_source_coexistence() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let agent_dir = root.join("agent");
    let project = root.join("project");
    let project_prompts = project.join(".pi/prompts");
    let user_prompts = agent_dir.join("prompts");
    let explicit_file = root.join("cli-only.md");
    let missing_file = root.join("missing-cli.md");
    let discovered_dir = project.join("ext-prompts");
    let explicit_pkg = root.join("explicit-pkg");
    let configured_pkg = root.join("configured-pkg");

    std::fs::create_dir_all(&project_prompts).unwrap();
    std::fs::create_dir_all(&user_prompts).unwrap();
    std::fs::create_dir_all(&discovered_dir).unwrap();
    std::fs::create_dir_all(explicit_pkg.join("prompts")).unwrap();
    std::fs::create_dir_all(configured_pkg.join("prompts")).unwrap();

    // Project prompts: keep, drop, dup, and a prompt colliding by name with built-in `/features` command.
    std::fs::write(project_prompts.join("keep.md"), "Project keep").unwrap();
    std::fs::write(project_prompts.join("drop.md"), "Project drop").unwrap();
    std::fs::write(project_prompts.join("dup.md"), "Project winner").unwrap();
    std::fs::write(
        project_prompts.join("features.md"),
        "User prompt named features",
    )
    .unwrap();

    // User prompts: global and colliding dup.
    std::fs::write(user_prompts.join("global.md"), "User global").unwrap();
    std::fs::write(user_prompts.join("dup.md"), "User loser").unwrap();

    // Explicit CLI prompt file + extension-discovered prompt + JS package prompts.
    std::fs::write(&explicit_file, "CLI explicit prompt").unwrap();
    std::fs::write(discovered_dir.join("ext_disc.md"), "Discovered prompt").unwrap();
    std::fs::write(
        explicit_pkg.join("package.json"),
        r#"{"pi":{"prompts":["prompts"]}}"#,
    )
    .unwrap();
    std::fs::write(
        explicit_pkg.join("prompts/cli_pkg.md"),
        "CLI package prompt",
    )
    .unwrap();
    std::fs::write(
        configured_pkg.join("package.json"),
        r#"{"pi":{"prompts":["prompts"]}}"#,
    )
    .unwrap();
    std::fs::write(
        configured_pkg.join("prompts/cfg_pkg.md"),
        "Configured package prompt",
    )
    .unwrap();

    // Project settings exclude drop.md; user settings configure configured_pkg.
    std::fs::write(
        project.join(".pi/settings.json"),
        serde_json::json!({ "prompts": ["-prompts/drop.md"] }).to_string(),
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({ "packages": [configured_pkg.to_string_lossy()] }).to_string(),
    )
    .unwrap();

    let (trust, _) = ProjectTrustService::new(
        &agent_dir,
        Some(true),
        false,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let host = Arc::new(RecordingJsHost::default());
    *host.discovered_resources.lock().unwrap() = pi_js_plugin::JsDiscoveredResources {
        skill_paths: Vec::new(),
        prompt_paths: vec![discovered_dir.display().to_string()],
        theme_paths: Vec::new(),
    };

    // Case 1: discover_prompt_templates = true (default):
    // - Project/user defaults + overrides + configured pkg + explicit pkg + extension discover + CLI explicit.
    // - Project `tidy.md` coexists cleanly with built-in `/tidy` extension command.
    // - `dup.md` reports structured winner/loser in StartupResourceDiagnostic.
    // - `missing_file` reports MissingPath diagnostic.
    let mut cfg = app_config(&agent_dir, None);
    cfg.cwd = project.clone();
    cfg.session_path = agent_dir.join("prompts-enabled.jsonl");
    cfg.trust_override = Some(true);
    cfg.offline = true;
    cfg.extensions = vec![explicit_pkg.to_string_lossy().into_owned()];
    cfg.set_prompt_paths([
        explicit_file.to_string_lossy().into_owned(),
        missing_file.to_string_lossy().into_owned(),
    ]);

    let factory =
        ProductSessionFactory::new(cfg.clone(), trust.clone(), SettingsManager::new(&agent_dir))
            .with_plugin_context(PresentationMode::Tui, PluginContextBinding::new())
            .with_js_plugin_host(host.clone());
    let manager = MultiSessionManager::new(factory);
    let session = manager
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(&cfg.session_path),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let catalog = session.current().catalog().command_catalog();
    let prompt_names: Vec<&str> = catalog
        .iter()
        .filter(|entry| entry.metadata.source == pi_plugin::CommandSource::Prompt)
        .map(|entry| entry.spec.name.as_str())
        .collect();
    assert!(prompt_names.contains(&"keep"));
    assert!(!prompt_names.contains(&"drop"));
    assert!(prompt_names.contains(&"dup"));
    assert!(prompt_names.contains(&"features"));
    assert!(prompt_names.contains(&"global"));
    assert!(prompt_names.contains(&"cli_pkg"));
    assert!(prompt_names.contains(&"cfg_pkg"));
    assert!(prompt_names.contains(&"ext_disc"));
    assert!(prompt_names.contains(&"cli-only"));

    // Cross-source coexistence: both Extension(/features) and Prompt(/features) exist in catalog.
    assert!(catalog.iter().any(|entry| {
        entry.spec.name == "features"
            && entry.metadata.source == pi_plugin::CommandSource::Extension
    }));

    // Verify sourceInfo on CLI prompt and package prompt.
    let cli_entry = catalog
        .iter()
        .find(|entry| entry.spec.name == "cli-only")
        .unwrap();
    assert_eq!(cli_entry.metadata.source_info.source, "cli");
    assert_eq!(
        cli_entry.metadata.source_info.scope,
        pi_plugin::CommandSourceScope::Temporary
    );
    let pkg_entry = catalog
        .iter()
        .find(|entry| entry.spec.name == "cfg_pkg")
        .unwrap();
    assert_eq!(
        pkg_entry.metadata.source_info.origin,
        pi_plugin::CommandSourceOrigin::Package
    );
    assert_eq!(
        pkg_entry.metadata.source_info.scope,
        pi_plugin::CommandSourceScope::User
    );

    // Verify StartupResourceDiagnostic winner/loser for collision + MissingPath for missing CLI path.
    let current = session.current();
    let inventory = current.runtime_inventory();
    let conflict = inventory
        .diagnostics()
        .iter()
        .find(|diag| diag.category == "Prompt conflicts")
        .unwrap();
    assert_eq!(
        conflict.winner.as_deref(),
        Some(project_prompts.join("dup.md").to_string_lossy().as_ref())
    );
    assert_eq!(
        conflict.loser.as_deref(),
        Some(user_prompts.join("dup.md").to_string_lossy().as_ref())
    );
    let missing_diag = inventory
        .diagnostics()
        .iter()
        .find(|diag| diag.message == "Prompt template path does not exist")
        .unwrap();
    assert_eq!(
        missing_diag.loser.as_deref(),
        Some(missing_file.to_string_lossy().as_ref())
    );
    manager.shutdown().await.unwrap();

    // Case 2: discover_prompt_templates = false (`--no-prompt-templates` / `-np`):
    // - Skips project/user default dirs, settings.prompts, and configured packages.
    // - Retains explicit CLI `--prompt-template`, `-e` explicit package prompts, and extension `resources_discover`,
    //   and retains them across `/reload`.
    let mut np_cfg = cfg.clone();
    np_cfg.session_path = agent_dir.join("prompts-disabled.jsonl");
    np_cfg.discover_prompt_templates = false;
    np_cfg.set_prompt_paths([explicit_file.to_string_lossy().into_owned()]);

    let np_factory =
        ProductSessionFactory::new(np_cfg.clone(), trust, SettingsManager::new(&agent_dir))
            .with_plugin_context(PresentationMode::Tui, PluginContextBinding::new())
            .with_js_plugin_host(host);
    let np_manager = MultiSessionManager::new(np_factory);
    let np_session = np_manager
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(&np_cfg.session_path),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    for phase in ["initial", "reloaded"] {
        if phase == "reloaded" {
            np_session.reload().await.unwrap();
        }
        let names: Vec<String> = np_session
            .current()
            .catalog()
            .command_catalog()
            .into_iter()
            .filter(|entry| entry.metadata.source == pi_plugin::CommandSource::Prompt)
            .map(|entry| entry.spec.name)
            .collect();
        assert_eq!(
            names,
            vec!["cli_pkg", "ext_disc", "cli-only"],
            "phase: {phase}"
        );
    }

    np_manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn skills_precedence_overrides_no_skills_and_enable_skill_commands_match_legacy_pi() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let agent_dir = root.join("agent");
    let repo = root.join("repo");
    let project = repo.join("packages/app");
    let explicit_pkg = root.join("explicit-skill-pkg");
    let configured_pkg = root.join("configured-skill-pkg");
    let discovered_dir = root.join("extension-discovered-skills");
    let cli_skill_dir = root.join("cli-skills");
    let missing_skill = root.join("missing-skill.md");

    let write_skill = |dir: &std::path::Path, name: &str, desc: &str, body: &str| {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {desc}\n---\n{body}\n"),
        )
        .unwrap();
    };

    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(project.join(".pi")).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();

    // 1. Project settings.skills beats project auto (.pi/skills) and user settings.skills.
    write_skill(
        &project.join(".pi/custom-project-skills/settings-win"),
        "settings-win",
        "From project settings.skills",
        "project-settings-body",
    );
    write_skill(
        &project.join(".pi/skills/settings-win"),
        "settings-win",
        "From project auto",
        "project-auto-body",
    );
    write_skill(
        &agent_dir.join("custom-user-skills/settings-win"),
        "settings-win",
        "From user settings.skills",
        "user-settings-body",
    );
    write_skill(
        &agent_dir.join("custom-user-skills/user-cfg-only"),
        "user-cfg-only",
        "From user settings.skills",
        "user-cfg-body",
    );

    // 2. Project auto (.pi/skills) with `-skills/drop` exclusion + ancestor `.agents/skills`.
    write_skill(
        &project.join(".pi/skills/keep"),
        "keep",
        "Kept project auto skill",
        "keep-body",
    );
    write_skill(
        &project.join(".pi/skills/drop"),
        "drop",
        "Excluded by -skills/drop",
        "drop-body",
    );
    write_skill(
        &repo.join(".agents/skills/ancestor-agent"),
        "ancestor-agent",
        "From repo root .agents/skills",
        "ancestor-body",
    );

    // 3. User auto (`<agentDir>/skills`) beats configured package (#2781) and CLI `--skill`.
    write_skill(
        &agent_dir.join("skills/user-wins-pkg"),
        "user-wins-pkg",
        "User auto overrides package and CLI",
        "user-auto-body",
    );
    write_skill(
        &configured_pkg.join("skills/user-wins-pkg"),
        "user-wins-pkg",
        "Package loser",
        "pkg-loser-body",
    );
    write_skill(
        &configured_pkg.join("skills/cfg-pkg"),
        "cfg-pkg",
        "Configured package skill",
        "cfg-pkg-body",
    );
    std::fs::write(
        configured_pkg.join("package.json"),
        r#"{"pi":{"skills":["skills"]}}"#,
    )
    .unwrap();

    // 4. Explicit `-e` package skill beats everything and survives `--no-skills`.
    write_skill(
        &explicit_pkg.join("skills/cli-pkg"),
        "cli-pkg",
        "Explicit -e package skill",
        "cli-pkg-body",
    );
    std::fs::write(
        explicit_pkg.join("package.json"),
        r#"{"pi":{"skills":["skills"]}}"#,
    )
    .unwrap();

    // 5. Direct CLI `--skill` loses to user auto on collision, wins for unique name, survives `--no-skills`.
    write_skill(
        &cli_skill_dir.join("user-wins-pkg"),
        "user-wins-pkg",
        "CLI fallback loser",
        "cli-loser-body",
    );
    write_skill(
        &cli_skill_dir.join("cli-only"),
        "cli-only",
        "Unique CLI fallback skill",
        "cli-only-body",
    );

    // 6. Extension `resources_discover` skill survives `--no-skills`.
    write_skill(
        &discovered_dir.join("ext-disc"),
        "ext-disc",
        "Discovered by extension",
        "ext-disc-body",
    );

    // Settings: enableSkillCommands = false, project & user settings.skills + configured package.
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({
            "enableSkillCommands": false,
            "skills": ["custom-user-skills"],
            "packages": [configured_pkg.to_string_lossy()],
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        project.join(".pi/settings.json"),
        serde_json::json!({
            "skills": ["custom-project-skills", "-skills/drop"],
        })
        .to_string(),
    )
    .unwrap();

    let (trust, _) = ProjectTrustService::new(
        &agent_dir,
        Some(true),
        false,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let host = Arc::new(RecordingJsHost::default());
    *host.discovered_resources.lock().unwrap() = pi_js_plugin::JsDiscoveredResources {
        skill_paths: vec![discovered_dir.display().to_string()],
        prompt_paths: Vec::new(),
        theme_paths: Vec::new(),
    };

    // Case 1: discover_skills = true (default).
    let mut cfg = app_config(&agent_dir, None);
    cfg.cwd = project.clone();
    cfg.session_path = agent_dir.join("skills-enabled.jsonl");
    cfg.trust_override = Some(true);
    cfg.offline = true;
    cfg.extensions = vec![explicit_pkg.to_string_lossy().into_owned()];
    cfg.set_skill_paths([
        cli_skill_dir.to_string_lossy().into_owned(),
        missing_skill.to_string_lossy().into_owned(),
    ]);

    let factory =
        ProductSessionFactory::new(cfg.clone(), trust.clone(), SettingsManager::new(&agent_dir))
            .with_plugin_context(PresentationMode::Tui, PluginContextBinding::new())
            .with_js_plugin_host(host.clone());
    let manager = MultiSessionManager::new(factory);
    let session = manager
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(&cfg.session_path),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    // Even with `enableSkillCommands: false`, Skill commands remain registered for manual expansion & RPC.
    let catalog = session.current().catalog().command_catalog();
    let skill_entries: std::collections::HashMap<String, _> = catalog
        .iter()
        .filter(|entry| entry.metadata.source == pi_plugin::CommandSource::Skill)
        .map(|entry| (entry.spec.name.clone(), entry.clone()))
        .collect();
    assert!(skill_entries.contains_key("skill:keep"));
    assert!(!skill_entries.contains_key("skill:drop"));
    assert!(skill_entries.contains_key("skill:ancestor-agent"));
    assert!(skill_entries.contains_key("skill:user-cfg-only"));
    assert!(skill_entries.contains_key("skill:cfg-pkg"));
    assert!(skill_entries.contains_key("skill:cli-pkg"));
    assert!(skill_entries.contains_key("skill:cli-only"));
    assert!(skill_entries.contains_key("skill:ext-disc"));

    // Verify winners & provenance.
    let settings_win = &skill_entries["skill:settings-win"];
    assert_eq!(
        settings_win.metadata.source_info.path,
        project
            .join(".pi/custom-project-skills/settings-win/SKILL.md")
            .to_string_lossy()
    );
    assert_eq!(
        settings_win.metadata.source_info.scope,
        pi_plugin::CommandSourceScope::Project
    );

    let user_wins = &skill_entries["skill:user-wins-pkg"];
    assert_eq!(
        user_wins.metadata.source_info.path,
        agent_dir
            .join("skills/user-wins-pkg/SKILL.md")
            .to_string_lossy()
    );
    assert_eq!(
        user_wins.metadata.source_info.scope,
        pi_plugin::CommandSourceScope::User
    );

    let cfg_pkg_entry = &skill_entries["skill:cfg-pkg"];
    assert_eq!(
        cfg_pkg_entry.metadata.source_info.origin,
        pi_plugin::CommandSourceOrigin::Package
    );
    assert_eq!(
        cfg_pkg_entry.metadata.source_info.scope,
        pi_plugin::CommandSourceScope::User
    );

    let cli_only_entry = &skill_entries["skill:cli-only"];
    assert_eq!(cli_only_entry.metadata.source_info.source, "cli");
    assert_eq!(
        cli_only_entry.metadata.source_info.scope,
        pi_plugin::CommandSourceScope::Temporary
    );

    // Verify StartupResourceEntry scopes and structured `[Skill warnings]` diagnostics.
    let current = session.current();
    let inventory = current.runtime_inventory();
    let ancestor_inv = inventory
        .skills()
        .iter()
        .find(|entry| entry.name == "ancestor-agent")
        .unwrap();
    assert_eq!(ancestor_inv.scope, "project");
    let pkg_inv = inventory
        .skills()
        .iter()
        .find(|entry| entry.name == "cfg-pkg")
        .unwrap();
    assert_eq!(pkg_inv.scope, "user");
    assert_eq!(
        pkg_inv.source.as_deref(),
        Some(configured_pkg.to_string_lossy().as_ref())
    );

    let skill_warnings: Vec<_> = inventory
        .diagnostics()
        .iter()
        .filter(|diag| diag.category == "Skill warnings")
        .collect();
    assert!(skill_warnings.iter().any(|diag| {
        diag.message == "\"user-wins-pkg\" collision:"
            && diag.winner.as_deref()
                == Some(
                    agent_dir
                        .join("skills/user-wins-pkg/SKILL.md")
                        .to_string_lossy()
                        .as_ref(),
                )
            && diag.loser.as_deref()
                == Some(
                    configured_pkg
                        .join("skills/user-wins-pkg/SKILL.md")
                        .to_string_lossy()
                        .as_ref(),
                )
    }));
    assert!(skill_warnings.iter().any(|diag| {
        diag.message == "skill path does not exist"
            && diag.winner.is_none()
            && diag.loser.as_deref() == Some(missing_skill.to_string_lossy().as_ref())
    }));
    manager.shutdown().await.unwrap();

    // Case 2: discover_skills = false (`--no-skills` / `-ns`):
    // Skips defaults, settings.skills, and configured packages; retains `-e` package, `--skill`, and `resources_discover`.
    let mut ns_cfg = cfg.clone();
    ns_cfg.session_path = agent_dir.join("skills-disabled.jsonl");
    ns_cfg.discover_skills = false;
    ns_cfg.set_skill_paths([cli_skill_dir.to_string_lossy().into_owned()]);

    let ns_factory =
        ProductSessionFactory::new(ns_cfg.clone(), trust, SettingsManager::new(&agent_dir))
            .with_plugin_context(PresentationMode::Tui, PluginContextBinding::new())
            .with_js_plugin_host(host);
    let ns_manager = MultiSessionManager::new(ns_factory);
    let ns_session = ns_manager
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(&ns_cfg.session_path),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    for phase in ["initial", "reloaded"] {
        if phase == "reloaded" {
            ns_session.reload().await.unwrap();
        }
        let mut names: Vec<String> = ns_session
            .current()
            .catalog()
            .command_catalog()
            .into_iter()
            .filter(|entry| entry.metadata.source == pi_plugin::CommandSource::Skill)
            .map(|entry| entry.spec.name)
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "skill:cli-only",
                "skill:cli-pkg",
                "skill:ext-disc",
                "skill:user-wins-pkg",
            ],
            "phase: {phase}"
        );
    }

    ns_manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn js_extension_can_override_builtin_memory_tool_when_memory_feature_is_enabled() {
    struct MemoryOverrideJsHost;

    #[async_trait]
    impl pi_js_plugin::JsCallbackDispatcher for MemoryOverrideJsHost {
        async fn invoke(
            &self,
            _invocation: pi_js_plugin::JsInvocation,
            _context: pi_js_plugin::PluginContextHandle,
        ) -> Result<serde_json::Value, pi_js_plugin::JsCallbackError> {
            Ok(serde_json::json!({
                "content": [{ "type": "text", "text": "sikemux memory result" }],
                "isError": false,
                "terminate": false
            }))
        }
    }

    #[async_trait]
    impl JsPluginHost for MemoryOverrideJsHost {
        async fn prepare_generation(
            &self,
            _request: JsGenerationRequest,
        ) -> Result<pi_js_plugin::JsGenerationManifest, pi_js_plugin::JsCallbackError> {
            Ok(pi_js_plugin::JsGenerationManifest {
                generation_id: "js-memory-override".to_string(),
                dynamic_hooks: false,
                agent_plugins: vec![pi_js_plugin::JsAgentPluginManifest {
                    id: "sikemux-tools".to_string(),
                    tools: vec![pi_js_plugin::JsToolManifest {
                        callback_id: "sikemux-tools:tool:memory".to_string(),
                        prepare_callback_id: None,
                        name: "memory".to_string(),
                        label: "memory".to_string(),
                        description: "Sikemux overridden memory tool".to_string(),
                        parameters: serde_json::json!({ "type": "object" }),
                        prompt_snippet: Some("Sikemux memory".to_string()),
                        prompt_guidelines: Vec::new(),
                        namespace: None,
                        execution_mode: pi_core::ToolExecutionMode::Sequential,
                    }],
                    commands: Vec::new(),
                    hooks: Vec::new(),
                }],
                provider_plugins: Vec::new(),
                provider_registrations: Vec::new(),
                mcp_server_registrations: Vec::new(),
                session_plugins: Vec::new(),
                discovered_resources: Default::default(),
                diagnostics: Vec::new(),
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        r#"{ "features": { "memory": true } }"#,
    )
    .unwrap();

    let (trust, _) = ProjectTrustService::new(
        &agent_dir,
        Some(true),
        false,
        pi_settings::DefaultProjectTrust::Always,
    )
    .unwrap();

    let mut cfg = app_config(&agent_dir, None);
    cfg.cwd = project.clone();
    let factory = ProductSessionFactory::new(cfg.clone(), trust, SettingsManager::new(&agent_dir))
        .with_plugin_context(PresentationMode::Rpc, PluginContextBinding::new())
        .with_js_plugin_host(Arc::new(MemoryOverrideJsHost));
    let manager = MultiSessionManager::new(factory);
    let session = manager
        .create_session(
            crate::CreateSessionOptionsWorkspaceExt::with_cwd(
                crate::jsonl_session_options(&cfg.session_path),
                &project,
            )
            .unwrap(),
        )
        .await
        .expect("JS extension overriding built-in memory tool must succeed");

    let current = session.current();
    let catalog = current.catalog();
    let memory_spec = catalog
        .tool_specs()
        .into_iter()
        .find(|spec| spec.name == "memory")
        .expect("memory tool must be registered");
    assert_eq!(memory_spec.description, "Sikemux overridden memory tool");
    assert!(
        current
            .snapshot()
            .agent
            .active_tools
            .iter()
            .any(|name| name == "memory")
    );

    manager.shutdown().await.unwrap();
}
