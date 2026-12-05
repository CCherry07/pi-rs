use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_core::{AbortHandle, ModelSelection, ProviderId, ThinkingLevel};
use pi_plugin_openai::CodexCredentials;
use pi_provider::{
    CredentialRepository, CredentialStore, HttpResponse, HttpTransport, OAuthRefreshFuture,
    StoredCredential, TransportError, map_env_lookup, pkce_s256_challenge, process_env_lookup,
};
use pi_runtime::{PiRuntime, RuntimeCompletionRequest};
use serde_json::{json, value::RawValue};

use super::{BuiltinProviderSet, ProviderCatalogConfig};

#[derive(Default)]
struct Capture(Mutex<Option<(String, BTreeMap<String, String>)>>);

#[async_trait]
impl HttpTransport for Capture {
    async fn post_json(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        _body: &Arc<RawValue>,
        _signal: pi_core::AbortSignal,
    ) -> Result<HttpResponse, TransportError> {
        *self.0.lock().unwrap() = Some((url.to_string(), headers.clone()));
        Err(TransportError::Request("captured without network".into()))
    }
}

struct FailingRepository;

#[async_trait]
impl CredentialRepository for FailingRepository {
    fn read_all(&self) -> Result<BTreeMap<String, StoredCredential>, String> {
        Err("corrupted credential payload".into())
    }

    async fn resolve_or_refresh(
        &self,
        _provider: &str,
        _signal: &pi_core::AbortSignal,
        _refresh: Box<dyn FnOnce(StoredCredential) -> OAuthRefreshFuture + Send>,
    ) -> Result<Option<StoredCredential>, String> {
        Err("corrupted credential payload".into())
    }
}

#[test]
fn invalid_transport_precedes_malformed_credentials_during_preparation() {
    let mut config = ProviderCatalogConfig::new(Arc::new(FailingRepository))
        .with_http_proxy(Some("http://[".into()));
    for result in [
        BuiltinProviderSet::prepare(&config),
        BuiltinProviderSet::prepare_with_overrides(
            &config,
            Some(CodexCredentials::default()),
            None,
        ),
    ] {
        let error = match result {
            Ok(_) => panic!("invalid proxy must reject preparation"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("invalid HTTP proxy"), "{error}");
        assert!(!error.contains("corrupted credential payload"), "{error}");
    }
    config.http_proxy = None;
    let error = match BuiltinProviderSet::prepare(&config) {
        Ok(_) => panic!("malformed credentials must reject preparation"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("corrupted credential payload"), "{error}");
}

#[tokio::test]
async fn default_catalog_ignores_injected_ambient_env_unless_opted_in() {
    let env = map_env_lookup(BTreeMap::from([
        ("ANTHROPIC_API_KEY".into(), "ambient-anthropic".into()),
        ("GEMINI_API_KEY".into(), "ambient-google".into()),
        ("MISTRAL_API_KEY".into(), "ambient-mistral".into()),
        ("OPENROUTER_API_KEY".into(), "ambient-openrouter".into()),
        ("XAI_API_KEY".into(), "ambient-xai".into()),
    ]));

    let isolated_config = ProviderCatalogConfig::from_store(CredentialStore::new());
    let isolated_runtime = BuiltinProviderSet::prepare(&isolated_config)
        .unwrap()
        .register_runtime(
            PiRuntime::builder().agent_options(pi_agent::AgentOptions {
                provider_id: ProviderId::new("anthropic"),
                model_id: pi_core::ModelId::new("claude-sonnet-4-5"),
                ..pi_agent::AgentOptions::default()
            }),
            &isolated_config,
        )
        .build()
        .unwrap();
    for id in ["anthropic", "google", "mistral", "openrouter", "xai"] {
        assert!(!isolated_runtime.provider_is_available(&ProviderId::new(id)));
    }

    let opted_in_config =
        ProviderCatalogConfig::from_store(CredentialStore::new()).with_env_lookup(env);
    let opted_in_runtime = BuiltinProviderSet::prepare(&opted_in_config)
        .unwrap()
        .register_runtime(
            PiRuntime::builder().agent_options(pi_agent::AgentOptions {
                provider_id: ProviderId::new("anthropic"),
                model_id: pi_core::ModelId::new("claude-sonnet-4-5"),
                ..pi_agent::AgentOptions::default()
            }),
            &opted_in_config,
        )
        .build()
        .unwrap();
    for id in ["anthropic", "google", "mistral", "openrouter", "xai"] {
        assert!(opted_in_runtime.provider_is_available(&ProviderId::new(id)));
    }
}

#[tokio::test]
async fn builtin_provider_factories_preserve_order_credentials_and_reload() {
    const CHILD: &str = "PI_PROVIDER_FACTORY_TEST";
    let exact_test = format!(
        "{}::builtin_provider_factories_preserve_order_credentials_and_reload",
        module_path!().trim_start_matches("pi_provider_catalog::")
    );
    let Ok(mode) = std::env::var(CHILD) else {
        let temporary = tempfile::tempdir().unwrap();
        for mode in ["stored", "environment", "environment-only", "missing"] {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .arg("--exact")
                .arg(&exact_test)
                .arg("--nocapture")
                .env_clear()
                .env("TMPDIR", temporary.path())
                .env("TMP", temporary.path())
                .env("TEMP", temporary.path())
                .env("HOME", temporary.path())
                .env("USERPROFILE", temporary.path())
                .env(CHILD, mode)
                .env("AZURE_OPENAI_BASE_URL", "https://azure.example/openai/v1")
                .env("AWS_REGION", "us-east-1")
                .env("AWS_EC2_METADATA_DISABLED", "true");
            if let Some(system_root) = std::env::var_os("SystemRoot") {
                command.env("SystemRoot", system_root);
            }
            if matches!(mode, "environment" | "environment-only") {
                for name in [
                    "ANTHROPIC_API_KEY",
                    "GEMINI_API_KEY",
                    "GOOGLE_CLOUD_API_KEY",
                    "XAI_API_KEY",
                    "MISTRAL_API_KEY",
                    "AZURE_OPENAI_API_KEY",
                    "OPENROUTER_API_KEY",
                    "COPILOT_GITHUB_TOKEN",
                    "AWS_BEARER_TOKEN_BEDROCK",
                    "RADIUS_API_KEY",
                ] {
                    command.env(name, "environment-key");
                }
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{mode}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    };
    let providers = [
        ("anthropic", "x-api-key"),
        ("google", "x-goog-api-key"),
        ("google-vertex", "x-goog-api-key"),
        ("xai", "Authorization"),
        ("mistral", "Authorization"),
        ("azure-openai-responses", "api-key"),
        ("openrouter", "Authorization"),
        ("github-copilot", "Authorization"),
        ("radius", "Authorization"),
        ("amazon-bedrock", "Authorization"),
    ];
    let store = CredentialStore::new();
    if !matches!(mode.as_str(), "environment-only" | "missing") {
        for (id, _) in providers {
            store.insert(id, StoredCredential::api_key("stored-key"));
        }
        store.insert(
            "github-copilot",
            StoredCredential::Oauth {
                access: "stored-key".into(),
                refresh: "refresh".into(),
                expires: 9_007_199_254_740_991.0,
                extra: BTreeMap::from([
                    ("enterpriseUrl".into(), json!("github.example.com")),
                    ("availableModelIds".into(), json!(["gemini-3.8-flash"])),
                ]),
            },
        );
    }
    for selected in providers
        .iter()
        .map(|(id, _)| *id)
        .chain(["openai-compatible", "openai-codex"])
    {
        for explicit in [None, Some("explicit-key".to_string())] {
            let config = ProviderCatalogConfig::from_store(store.clone())
                .with_ambient_host_environment(process_env_lookup())
                .with_primary_provider(selected)
                .with_primary_api_key(explicit.clone());
            let capture = Arc::new(Capture::default());
            let transport: Arc<dyn HttpTransport> = capture.clone();
            let prepared = BuiltinProviderSet::prepare_with_overrides(
                &config,
                Some(CodexCredentials::default()),
                Some(transport.clone()),
            )
            .unwrap();
            assert!(Arc::ptr_eq(&prepared.transport(), &transport));
            let runtime = prepared
                .register_runtime(
                    PiRuntime::builder().agent_options(pi_agent::AgentOptions {
                        provider_id: ProviderId::new("anthropic"),
                        model_id: pi_core::ModelId::new("claude-sonnet-4-5"),
                        ..pi_agent::AgentOptions::default()
                    }),
                    &config,
                )
                .build()
                .unwrap();
            let mut expected = vec![
                "openai-provider",
                "anthropic-provider",
                "openai-codex-provider",
                "xai-provider",
                "google-provider",
                "google-vertex-provider",
                "mistral-provider",
                "azure-openai-provider",
                "openrouter-provider",
                "github-copilot-provider",
                "amazon-bedrock-provider",
            ];
            match selected {
                "openai-compatible" => expected.insert(0, "openai-compatible-provider"),
                "openai-codex" | "xai" => {
                    let id = if selected == "xai" {
                        "xai-provider"
                    } else {
                        "openai-codex-provider"
                    };
                    expected.retain(|existing| *existing != id);
                    expected.insert(0, id);
                }
                _ => {}
            }
            let mut expected: Vec<String> = expected.into_iter().map(str::to_owned).collect();
            expected.pop();
            expected.extend(
                pi_plugin_gateways::gateway_definitions()
                    .iter()
                    .map(|definition| format!("{}-provider", definition.id)),
            );
            expected.push("radius-provider".into());
            expected.push("amazon-bedrock-provider".into());
            for reload in [false, true] {
                if reload {
                    runtime.reload().await.unwrap();
                }
                assert_eq!(
                    runtime
                        .provider_plugin_order()
                        .iter()
                        .map(|id| id.as_str())
                        .collect::<Vec<_>>(),
                    expected
                );
                for (provider, header) in providers {
                    let overridden = provider == selected && explicit.is_some();
                    let expected_available = mode != "missing" || overridden;
                    assert_eq!(
                        runtime.provider_is_available(&ProviderId::new(provider)),
                        expected_available,
                        "{mode}: {provider}, selected {selected}, reload {reload}"
                    );
                    let available = runtime
                        .query_available_models_of_type(
                            pi_core::ModelType::Chat,
                            Some(&provider.into()),
                            AbortHandle::new().1,
                        )
                        .await
                        .unwrap();
                    assert_eq!(
                        !available.is_empty(),
                        expected_available,
                        "{mode}: {provider}, selected {selected}, reload {reload}"
                    );
                    if !expected_available {
                        continue;
                    }
                    let model = runtime
                        .models()
                        .into_iter()
                        .find(|model| model.provider.as_str() == provider)
                        .unwrap();
                    let request = RuntimeCompletionRequest {
                        system_prompt: "test".into(),
                        messages: Vec::new(),
                        model: Some(ModelSelection {
                            provider: model.provider,
                            model_id: model.id,
                        }),
                        thinking_level: ThinkingLevel::Off,
                        thinking_budgets: None,
                        max_output_tokens: Some(16),
                        cache_retention: None,
                        routing_session_id: None,
                    };
                    *capture.0.lock().unwrap() = None;
                    let (_, signal) = AbortHandle::new();
                    assert!(runtime.complete(request, signal).await.is_err());
                    let (url, headers) = capture
                        .0
                        .lock()
                        .unwrap()
                        .take()
                        .unwrap_or_else(|| panic!("{provider} did not reach the transport"));
                    let key = if overridden {
                        "explicit-key"
                    } else if mode == "environment-only"
                        || (mode == "environment"
                            && !matches!(provider, "google-vertex" | "amazon-bedrock"))
                    {
                        "environment-key"
                    } else {
                        "stored-key"
                    };
                    let expected_header = if header == "Authorization" {
                        format!("Bearer {key}")
                    } else {
                        key.into()
                    };
                    assert_eq!(
                        headers.get(header),
                        Some(&expected_header),
                        "{provider}, selected {selected}, reload {reload}"
                    );
                    if provider == "github-copilot" {
                        let models = runtime
                            .models()
                            .into_iter()
                            .filter(|model| model.provider.as_str() == provider)
                            .count();
                        assert!(models > 1);
                        let available = runtime.available_models_of_type(
                            pi_core::ModelType::Chat,
                            Some(&provider.into()),
                        );
                        assert_eq!(
                            available.len(),
                            if mode == "stored" && !overridden {
                                1
                            } else {
                                models
                            }
                        );
                        assert_eq!(
                            runtime
                                .query_available_models_of_type(
                                    pi_core::ModelType::Chat,
                                    Some(&provider.into()),
                                    AbortHandle::new().1,
                                )
                                .await
                                .unwrap(),
                            available
                        );
                        assert_eq!(
                            url.starts_with("https://copilot-api.github.example.com/"),
                            !overridden && matches!(mode.as_str(), "stored" | "environment")
                        );
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn custom_radius_oauth_provider_refreshes_catalog_over_http_without_disk() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    assert_eq!(
        pkce_s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = format!("http://{}", listener.local_addr().unwrap());
    let gateway_v1 = format!("{gateway}/v1");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = [0u8; 4096];
        let count = socket.read(&mut buffer).await.unwrap();
        let request = String::from_utf8_lossy(&buffer[..count]);
        assert!(request.starts_with("GET /v1/config "));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer rad-oauth-token")
        );
        let body = json!({
            "baseUrl": gateway_v1,
            "models": [{
                "id": "org-balanced",
                "name": "Org Balanced",
                "reasoning": true,
                "input": ["text"],
                "cost": {"input": 1.0, "output": 2.0, "cacheRead": 0.1, "cacheWrite": 0.0},
                "contextWindow": 200000,
                "maxTokens": 16000
            }]
        })
        .to_string();
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });

    let store = CredentialStore::new().with_credential(
        "radius-org",
        StoredCredential::Oauth {
            access: "rad-oauth-token".into(),
            refresh: "rad-refresh-token".into(),
            expires: 9_007_199_254_740_991.0,
            extra: BTreeMap::from([
                ("oauthProvider".into(), json!("radius")),
                ("gatewayUrl".into(), json!(gateway)),
            ]),
        },
    );
    let config = ProviderCatalogConfig::from_store(store).with_provider_model_config(
        "radius-org",
        json!({
            "name": "Radius Org",
            "baseUrl": format!("{gateway}/v1"),
            "oauth": "radius"
        }),
    );
    let (prepared, diagnostics) = BuiltinProviderSet::prepare_with_catalog(&config, None)
        .await
        .unwrap();
    assert!(diagnostics.is_empty());
    assert!(
        prepared
            .refreshed_radius_models()
            .contains_key("radius-org")
    );
    let models = prepared.models_snapshot().unwrap();
    let runtime = prepared
        .register_runtime(
            PiRuntime::builder().agent_options(pi_agent::AgentOptions {
                provider_id: ProviderId::new("radius-org"),
                model_id: pi_core::ModelId::new("org-balanced"),
                ..pi_agent::AgentOptions::default()
            }),
            &config,
        )
        .provider_plugin(models)
        .build()
        .unwrap();

    server.await.unwrap();
    let spec = runtime
        .model(
            &ProviderId::new("radius-org"),
            &pi_core::ModelId::new("org-balanced"),
        )
        .expect("dynamic Radius model registered");
    assert_eq!(spec.api, "pi-messages");
    assert!(runtime.provider_is_available(&ProviderId::new("radius-org")));
}

#[tokio::test]
async fn offline_prepare_with_catalog_skips_openrouter_network_refresh() {
    let store = CredentialStore::new().with_api_key("openrouter", "offline-test-key");
    let config = ProviderCatalogConfig::from_store(store)
        .with_offline(true)
        .with_provider_model_config(
            "openrouter",
            json!({
                "baseUrl": "http://127.0.0.1:9/api/v1"
            }),
        );
    let (prepared, diagnostics) = BuiltinProviderSet::prepare_with_catalog(&config, None)
        .await
        .unwrap();
    assert!(diagnostics.is_empty());
    assert!(prepared.stored_credentials.contains_key("openrouter"));
}
