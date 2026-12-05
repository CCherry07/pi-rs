//! Proves a programmable, diskless domain built on `pi::AgentHarness` takes pure data
//! and traits—without `memory`/`disk` mode switches, `.pi` directories, or ambient OS env leaks.

use std::sync::Arc;

use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
use pi::{AgentHarness, CreateSessionOptions};
use pi_core::{ContentBlock, Message, ModelSelection};
use pi_plugin_tool_images::ToolResultImageNormalizer;
use pi_provider_catalog::{
    AuthCheckDefaults, AuthCheckOptions, AuthCheckStatus, BuiltinProviderSet, CredentialStore,
    ProviderCatalogConfig, check_provider_auth,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;

#[tokio::test]
async fn programmable_harness_routes_pure_data_configs_without_disk_or_env_concepts() {
    let captured_auth = Arc::new(Mutex::new(None::<String>));
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(captured): State<Arc<Mutex<Option<String>>>>,
                 headers: HeaderMap,
                 Json(_body): Json<Value>| async move {
                    *captured.lock().await = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    let sse = concat!(
                        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Order ORD-99 confirmed.\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
                        "data: [DONE]\n\n",
                    );
                    ([("content-type", "text/event-stream")], sse)
                },
            ),
        )
        .with_state(captured_auth.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let credentials =
        CredentialStore::new().with_api_key("tenant-gateway", "sk-programmatic-tenant-secret");
    let catalog_config = ProviderCatalogConfig::from_store(credentials)
        .with_offline(true)
        .with_provider_model_config(
            "tenant-gateway",
            json!({
                "api": "openai-completions",
                "baseUrl": endpoint,
                "models": [{
                    "id": "fulfillment-v1",
                    "name": "Fulfillment Model"
                }]
            }),
        );

    let auth_check = check_provider_auth(
        &catalog_config,
        &AuthCheckDefaults {
            default_provider: Some("tenant-gateway".into()),
            default_model: Some("fulfillment-v1".into()),
            ..AuthCheckDefaults::default()
        },
        &AuthCheckOptions {
            credentials: true,
            ..AuthCheckOptions::default()
        },
    )
    .await;
    assert_eq!(auth_check.status, AuthCheckStatus::Ready);
    assert_eq!(auth_check.provider, "tenant-gateway");
    assert_eq!(
        auth_check.credentials.as_deref(),
        Some("sk-programmatic-tenant-secret")
    );

    // Unconfigured providers remain NotReady in programmable mode regardless of host env.
    let unconfigured_check = check_provider_auth(
        &catalog_config,
        &AuthCheckDefaults::default(),
        &AuthCheckOptions {
            provider: Some("mistral".into()),
            ..AuthCheckOptions::default()
        },
    )
    .await;
    assert_eq!(unconfigured_check.status, AuthCheckStatus::NotReady);

    let (providers, diagnostics) = BuiltinProviderSet::prepare_with_catalog(&catalog_config, None)
        .await
        .unwrap();
    assert!(diagnostics.is_empty());

    let builder = AgentHarness::builder(
        ModelSelection::new("tenant-gateway", "fulfillment-v1"),
        "You are a stateless order-processing service.",
    )
    .plugin_factory(ToolResultImageNormalizer::default);
    let harness = providers.register_harness(builder, &catalog_config).build();

    let session = harness
        .sessions()
        .create_session(CreateSessionOptions::ephemeral())
        .await
        .unwrap();
    session.current().prompt("Confirm ORD-99").await.unwrap();

    assert_eq!(
        captured_auth.lock().await.as_deref(),
        Some("Bearer sk-programmatic-tenant-secret")
    );
    let assistant_text = session
        .current()
        .snapshot()
        .agent
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Assistant(assistant) => {
                assistant.content.iter().find_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
            }
            _ => None,
        });
    assert_eq!(assistant_text.as_deref(), Some("Order ORD-99 confirmed."));

    harness.sessions().shutdown().await.unwrap();
    server.abort();
}
