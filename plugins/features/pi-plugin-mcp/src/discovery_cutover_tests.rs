use serde_json::value::RawValue;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use crate::discovery::{DiscoveryRequest, DiscoveryResult, MCP_PROTOCOL_VERSION};
use crate::peer::{McpNotification, McpOutbound, McpPeerHandler, McpServerRequest};
use crate::service::McpService;

fn document(raw: &str) -> Arc<RawValue> {
    pi_core::json::parse_raw_value(raw.as_bytes()).unwrap()
}

struct Handler;

#[async_trait]
impl McpPeerHandler for Handler {
    async fn handle_request(
        &self,
        _request: McpServerRequest,
    ) -> Result<Arc<RawValue>, crate::peer::McpHandlerError> {
        unreachable!("fixture does not publish server requests")
    }

    async fn handle_progress(&self, _notification: McpNotification) {}

    async fn handle_notification(&self, _notification: McpNotification) {}
}

#[test]
fn protocol_2026_07_28_is_the_only_accepted_version() {
    assert_eq!(MCP_PROTOCOL_VERSION, "2026-07-28");
    for raw in [
        r#"{"resultType":"complete","supportedVersions":["2025-03-26"],"capabilities":{}}"#,
        r#"{"resultType":"complete","supportedVersions":["2024-11-05","2025-03-26"],"capabilities":{}}"#,
    ] {
        assert!(DiscoveryResult::decode(document(raw)).is_err(), "{raw}");
    }
}

#[tokio::test]
async fn server_discover_is_the_only_setup_lifecycle() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let service = McpService::start(Arc::new(Handler), 4, 4, 4, {
        let seen = seen.clone();
        move |mut channels, inbound, cancellation| async move {
            let Some(McpOutbound::Request { id, method, .. }) = channels.data_rx.recv().await
            else {
                panic!("expected direct discovery request")
            };
            seen.lock().unwrap().push(method);
            let response = format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{{}}}}}}"#,
                std::str::from_utf8(id.as_bytes()).unwrap()
            );
            inbound
                .send(
                    crate::protocol::McpProtocolCodec::standard()
                        .decode(response.into_bytes())
                        .unwrap()
                        .into(),
                )
                .await
                .unwrap();
            cancellation.cancelled().await;
            Ok(())
        }
    });

    service
        .discover(DiscoveryRequest::new(), Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(seen.lock().unwrap().as_slice(), ["server/discover"]);
    service.close(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn discover_request_has_required_2026_07_28_client_context_in_params_meta() {
    let request = DiscoveryRequest::new();
    let params: serde_json::Value = serde_json::from_str(request.params().get()).unwrap();
    assert_eq!(
        params["_meta"]["io.modelcontextprotocol/protocolVersion"],
        "2026-07-28"
    );
    assert!(params["_meta"]["io.modelcontextprotocol/clientInfo"].is_object());
    assert!(params["_meta"]["io.modelcontextprotocol/clientCapabilities"].is_object());
}

#[test]
fn discover_response_accepts_current_fields_and_server_info_meta() {
    let result = DiscoveryResult::decode(document(
        r#"{
            "resultType":"complete",
            "supportedVersions":["2026-07-28"],
            "capabilities":{"tools":{"listChanged":true},"resources":{}},
            "instructions":"Use the catalog",
            "ttlMs":60000,
            "cacheScope":"private",
            "_meta":{"io.modelcontextprotocol/serverInfo":{"name":"catalog","version":"1.2.3","vendor":"kept"},"opaque":{"kept":true}}
        }"#,
    ))
    .unwrap();

    assert_eq!(result.result_type(), "complete");
    assert_eq!(result.selected_version(), MCP_PROTOCOL_VERSION);
    assert_eq!(result.instructions(), Some("Use the catalog"));
    assert_eq!(result.ttl_ms(), Some(60_000));
    assert_eq!(result.cache_scope(), Some("private"));
    assert_eq!(result.server_info().unwrap().name(), "catalog");
    assert!(
        std::str::from_utf8(result.meta().unwrap().get().as_bytes())
            .unwrap()
            .contains("opaque")
    );
}

#[test]
fn discover_rejects_missing_current_supported_version_and_invalid_cache_scope() {
    for raw in [
        r#"{"resultType":"complete","capabilities":{}}"#,
        r#"{"resultType":"complete","supportedVersions":[],"capabilities":{}}"#,
        r#"{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{},"cacheScope":"PUBLIC"}"#,
        r#"{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{},"cacheScope":"shared"}"#,
    ] {
        assert!(DiscoveryResult::decode(document(raw)).is_err(), "{raw}");
    }
}

#[test]
fn legacy_initialize_requires_the_full_shape_and_a_supported_version() {
    let accepted = DiscoveryResult::from_initialize(document(
        r#"{"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"legacy","version":"1"}}"#,
    ))
    .unwrap();
    assert_eq!(accepted.selected_version(), "2025-03-26");

    for raw in [
        r#"{"protocolVersion":"future","capabilities":{},"serverInfo":{"name":"legacy","version":"1"}}"#,
        r#"{"protocolVersion":"2025-03-26","serverInfo":{"name":"legacy","version":"1"}}"#,
        r#"{"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"legacy"}}"#,
    ] {
        assert!(
            DiscoveryResult::from_initialize(document(raw)).is_err(),
            "{raw}"
        );
    }
}

#[test]
fn discover_distinguishes_unrecognized_empty_object_from_malformed_discovery_result() {
    assert!(matches!(
        DiscoveryResult::decode(document("{}")),
        Err(crate::discovery::DiscoveryError::UnrecognizedResponse)
    ));
    assert!(matches!(
        DiscoveryResult::decode(document(r#"{"resultType":"complete"}"#)),
        Err(crate::discovery::DiscoveryError::MissingField(
            "supportedVersions"
        ))
    ));
}
