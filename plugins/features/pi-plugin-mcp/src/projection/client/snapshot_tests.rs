use super::*;
use pi_core::json::parse_raw_value;
use pi_plugin::ToolExposure;
use serde_json::{Value, json};

use crate::peer::McpOutbound;
use crate::protocol::McpProtocolCodec;
use crate::transport::McpTransportIncoming;

fn raw(value: Value) -> Arc<RawValue> {
    parse_raw_value(value.to_string().as_bytes()).unwrap()
}

async fn connection(name: &str) -> Arc<McpConnection> {
    let handler = McpClientHandler::new(None);
    let service = McpService::start(Arc::new(handler.clone()), 8, 8, 8, {
        move |mut channels, inbound, cancellation| async move {
            loop {
                let outbound = tokio::select! {
                    () = cancellation.cancelled() => return Ok(()),
                    outbound = channels.data_rx.recv() => outbound,
                };
                let Some(McpOutbound::Request { id, .. }) = outbound else {
                    continue;
                };
                let response = format!(
                    r#"{{"jsonrpc":"2.0","id":{},"result":{{"content":[{{"type":"text","text":"still connected"}}]}}}}"#,
                    id.raw().get()
                );
                let message = McpProtocolCodec::standard()
                    .decode(response.into_bytes())
                    .unwrap();
                inbound
                    .send(McpTransportIncoming::associated(message, id))
                    .await
                    .unwrap();
            }
        }
    });
    let metadata = DiscoveryResult::decode(raw(json!({
        "resultType":"server",
        "supportedVersions":["2026-07-28"],
        "capabilities":{"tools":{},"resources":{}},
        "instructions":"  Shared inventory instructions.  "
    })))
    .unwrap();
    connected_transport(name.into(), None, metadata, handler, service)
}

fn remote(name: &str) -> McpToolSpec {
    McpToolSpec::decode(raw(json!({
        "name":name,
        "description":"Original tool description",
        "inputSchema":{"type":"object"}
    })))
    .unwrap()
}

fn auth_required(name: &str) -> McpAuthorizationRequired {
    McpAuthorizationRequired {
        server: name.into(),
        provider: None,
        static_authorization: false,
        challenge: None,
    }
}

#[tokio::test]
async fn from_connections_freezes_inventory_policy_names_and_resource_metadata() {
    let connection = connection("shared").await;
    let mut inventory = vec![remote("echo"), remote("a-b"), remote("a_b")];
    let old_policy = McpServerPolicy {
        description: Some("Old generation".into()),
        timeout: Duration::from_secs(1),
        tool_exposure: vec![("a-b".into(), McpExposure::Hidden)],
        ..McpServerPolicy::direct()
    };
    let old = McpToolSet::from_connections(
        vec![(connection.clone(), inventory.clone(), old_policy.clone())],
        vec![auth_required("pending")],
    )
    .unwrap();
    let old_tools = old.tools();
    assert_eq!(old_tools.len(), 2);
    assert_eq!(old.offered_tools("shared").len(), 3);
    assert_eq!(old.authorization_required()[0].server, "pending");
    assert_eq!(old.inner.resource_tools.len(), 3);
    assert_eq!(
        old.resource_discovery()
            .namespace
            .unwrap()
            .instructions
            .as_deref(),
        Some("Instructions for MCP resources from `shared`:\nShared inventory instructions.")
    );
    let alias = old_tools
        .iter()
        .find(|tool| tool.remote_name == "a_b")
        .unwrap();
    // The hidden collision peer still contributes to deterministic name assignment.
    assert_eq!(alias.name, qualified_tool_name("shared", "a_b", |_| true));

    inventory[0].description = Some("Updated tool description".into());
    inventory.push(remote("new"));
    let next_policy = McpServerPolicy {
        exposure: McpExposure::Hidden,
        description: Some("Next generation".into()),
        timeout: Duration::from_secs(5),
        tool_exposure: vec![
            ("echo".into(), McpExposure::Deferred),
            ("a_b".into(), McpExposure::Direct),
            ("new".into(), McpExposure::Direct),
        ],
        ..Default::default()
    };
    let next = McpToolSet::from_connections(
        vec![(connection.clone(), inventory, next_policy.clone())],
        Vec::new(),
    )
    .unwrap();
    assert_eq!(old.tools(), old_tools);
    assert_eq!(old.offered_tools("shared").len(), 3);
    assert_eq!(next.tools().len(), 3);
    assert_eq!(next.offered_tools("shared").len(), 4);
    assert!(next.inner.resource_tools.is_empty());
    assert_eq!(old.inner.servers[0].policy, old_policy);
    assert_eq!(next.inner.servers[0].policy, next_policy);
    assert!(!Arc::ptr_eq(&old.inner.servers[0], &next.inner.servers[0]));
    assert!(Arc::ptr_eq(
        &old.inner.servers[0].connection,
        &next.inner.servers[0].connection
    ));
    let (_, old_registry) = pi_plugin::RegistriesBuilder::new()
        .register_plugins(vec![old.plugin()])
        .unwrap();
    let (_, next_registry) = pi_plugin::RegistriesBuilder::new()
        .register_plugins(vec![next.plugin()])
        .unwrap();
    let old_info = old_registry
        .tool_infos()
        .into_iter()
        .find(|tool| tool.spec.name == "mcp__shared__echo")
        .unwrap();
    let next_info = next_registry
        .tool_infos()
        .into_iter()
        .find(|tool| tool.spec.name == "mcp__shared__echo")
        .unwrap();
    assert_eq!(old_info.discovery.exposure, ToolExposure::Direct);
    assert_eq!(next_info.discovery.exposure, ToolExposure::Deferred);
    assert_eq!(
        next_info
            .discovery
            .namespace
            .unwrap()
            .instructions
            .as_deref(),
        Some("Shared inventory instructions.")
    );
    drop(next);
    assert_eq!(old.tools(), old_tools);
    assert!(!connection.is_closed());
    connection.close().await.unwrap();
}

#[tokio::test]
async fn quarantined_final_view_keeps_names_transport_and_original_pool_frozen() {
    let connection = connection("shared").await;
    for exposure in [
        McpExposure::Direct,
        McpExposure::Deferred,
        McpExposure::Codemode,
    ] {
        let original = McpToolSet::from_connections(
            vec![(
                connection.clone(),
                vec![remote("a-b"), remote("a_b"), remote("echo")],
                McpServerPolicy {
                    exposure,
                    ..Default::default()
                },
            )],
            vec![auth_required("pending")],
        )
        .unwrap();
        let frozen = original.tools();
        let blocked = frozen
            .iter()
            .find(|tool| tool.remote_name == "a-b")
            .unwrap()
            .name
            .clone();
        let filtered = original.without_tools(&[blocked.clone(), "absent".into()]);
        let expected = frozen
            .iter()
            .filter(|tool| tool.name != blocked)
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(filtered.tools(), expected);
        assert_eq!(original.tools(), frozen);
        assert!(Arc::ptr_eq(
            &original.inner.servers[0],
            &filtered.inner.servers[0]
        ));
        assert_eq!(filtered.authorization_required()[0].server, "pending");
        assert_eq!(
            filtered.inner.resource_tools.len(),
            original.inner.resource_tools.len()
        );
        assert_eq!(
            original
                .offered_tools("shared")
                .iter()
                .find(|tool| tool.name == "a-b")
                .unwrap()
                .exposure,
            exposure
        );
        assert_eq!(
            filtered
                .offered_tools("shared")
                .iter()
                .find(|tool| tool.name == "a-b")
                .unwrap()
                .exposure,
            McpExposure::Hidden
        );
        assert!(!filtered.tool_names().contains(&blocked));
        let (_, registry) = pi_plugin::RegistriesBuilder::new()
            .register_plugins(vec![filtered.plugin()])
            .unwrap();
        assert!(registry.tool(&blocked).is_none());
        assert!(
            registry
                .tool_infos()
                .iter()
                .all(|tool| tool.spec.name != blocked)
        );
        for tool in &expected {
            assert!(registry.tool(&tool.name).is_some());
        }
        let blocked_original = original
            .inner
            .tools
            .iter()
            .find(|tool| tool.descriptor.name == blocked)
            .unwrap();
        let (_, signal) = pi_core::AbortHandle::new();
        let (updates, _) = ToolUpdateSink::channel();
        let result = blocked_original
            .execute(
                ToolContext::standalone(PathBuf::from("/tmp"), signal),
                "call".into(),
                raw(json!({})),
                updates,
            )
            .await
            .unwrap();
        assert_eq!(
            result.content,
            vec![ContentBlock::Text(TextContent::new("still connected"))]
        );
        assert!(!connection.is_closed());
    }
    connection.close().await.unwrap();
}

#[tokio::test]
async fn from_connections_rejects_collisions_without_closing_retained_transports() {
    let first = connection("server-a").await;
    let alias = connection("server_a").await;
    let policy = McpServerPolicy::direct();
    let offered = vec![remote("echo")];
    let old = McpToolSet::from_connections(
        vec![(first.clone(), offered.clone(), policy.clone())],
        Vec::new(),
    )
    .unwrap();
    let frozen = old.tools();
    let candidate = || (first.clone(), offered.clone(), policy.clone());
    assert!(matches!(
        McpToolSet::from_connections(vec![candidate(), candidate()], Vec::new()),
        Err(McpError::DuplicateServerName(name)) if name == "server-a"
    ));
    assert!(matches!(
        McpToolSet::from_connections(
            vec![
                candidate(),
                (alias.clone(), offered.clone(), policy.clone())
            ],
            Vec::new(),
        ),
        Err(McpError::DuplicateNamespace(_))
    ));
    assert!(matches!(
        McpToolSet::from_connections(vec![candidate()], vec![auth_required("server-a")]),
        Err(McpError::DuplicateServerName(_))
    ));
    assert!(matches!(
        McpToolSet::from_connections(
            vec![(first.clone(), vec![remote("echo"), remote("echo")], policy)],
            Vec::new(),
        ),
        Err(McpError::DuplicateTool(name)) if name == "server-a/echo"
    ));
    assert_eq!(old.tools(), frozen);
    assert!(!first.is_closed());
    assert!(!alias.is_closed());
    let (_, signal) = pi_core::AbortHandle::new();
    let (updates, _) = ToolUpdateSink::channel();
    let result = old.inner.tools[0]
        .execute(
            ToolContext::standalone(PathBuf::from("/tmp"), signal),
            "call".into(),
            raw(json!({})),
            updates,
        )
        .await
        .unwrap();
    assert_eq!(
        result.content,
        vec![ContentBlock::Text(TextContent::new("still connected"))]
    );
    first.close().await.unwrap();
    alias.close().await.unwrap();
}
