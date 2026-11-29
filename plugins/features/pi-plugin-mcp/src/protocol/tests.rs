use std::time::{Duration, Instant};

use pi_core::json::{JsonBudget, JsonDocument, JsonErrorKind, JsonKind, JsonPolicy};
use rmcp::model::{ClientJsonRpcMessage, ServerJsonRpcMessage};

use super::*;

static TEST_POLICY: JsonPolicy = JsonPolicy::new(
    "mcp.protocol.test",
    16 * 1024 * 1024,
    16 * 1024 * 1024,
    Duration::from_secs(30),
);
static TINY_INPUT_POLICY: JsonPolicy =
    JsonPolicy::new("mcp.protocol.tiny-input", 64, 64, Duration::from_secs(30));
static TINY_ID_SCAN_WORK_POLICY: JsonPolicy = JsonPolicy::new(
    "mcp.protocol.tiny-id-scan-work",
    0,
    0,
    Duration::from_secs(30),
)
.with_max_work_units(4 * 1024 - 1);

fn codec() -> McpProtocolCodec {
    McpProtocolCodec::with_policies(McpProtocolPolicies::injected(&TEST_POLICY))
}

fn object_member(document: &JsonDocument, expected: &str) -> JsonDocument {
    let mut budget = JsonBudget::start(&TEST_POLICY, None).unwrap();
    let mut object = document.object(&mut budget).unwrap();
    while let Some((name, value)) = object.next_decoded_member().unwrap() {
        if name == expected {
            return value.share();
        }
    }
    panic!("missing fixture member {expected}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessageKind {
    Request,
    Notification,
    Response,
    Error,
}

fn client_message_kind(message: &ClientJsonRpcMessage) -> MessageKind {
    match message {
        rmcp::model::JsonRpcMessage::Request(_) => MessageKind::Request,
        rmcp::model::JsonRpcMessage::Notification(_) => MessageKind::Notification,
        rmcp::model::JsonRpcMessage::Response(_) => MessageKind::Response,
        rmcp::model::JsonRpcMessage::Error(_) => MessageKind::Error,
    }
}

fn server_message_kind(message: &ServerJsonRpcMessage) -> MessageKind {
    match message {
        rmcp::model::JsonRpcMessage::Request(_) => MessageKind::Request,
        rmcp::model::JsonRpcMessage::Notification(_) => MessageKind::Notification,
        rmcp::model::JsonRpcMessage::Response(_) => MessageKind::Response,
        rmcp::model::JsonRpcMessage::Error(_) => MessageKind::Error,
    }
}

fn incoming_kind(message: &McpIncoming) -> MessageKind {
    match message {
        McpIncoming::Request { .. } => MessageKind::Request,
        McpIncoming::Notification { .. } => MessageKind::Notification,
        McpIncoming::Response { .. } => MessageKind::Response,
        McpIncoming::Error { .. } => MessageKind::Error,
        McpIncoming::Batch { .. } => panic!("single-message fixture decoded as a batch"),
    }
}

#[test]
fn request_routes_shallow_heads_and_preserves_open_fields_exactly() {
    let mut source = b" \r\n ".to_vec();
    source.extend_from_slice(br#"{"jsonrpc":"2.0", "id" : "req\u002d1", "method":"tools/call", "params" : {"name":"echo", "arguments" : {"same":1,"same":2,"nested" : [ true , {"x":"\\u0061"}]}, "_meta" : {"trace":"abc"}}, "x-vendor" : {"untouched" : [3, 2, 1]}}"#);
    source.extend_from_slice(b" \t");
    let incoming = codec().decode(source.clone()).unwrap();
    let McpIncoming::Request {
        envelope,
        id,
        method,
        params: Some(params),
    } = incoming
    else {
        panic!("expected request")
    };

    assert_eq!(envelope.as_bytes(), source);
    assert_eq!(method, "tools/call");
    assert_eq!(id.kind(), JsonKind::String);
    assert_eq!(id.string_value(), Some("req-1"));
    assert_eq!(id.as_bytes(), br#""req\u002d1""#);
    assert!(params.shares_source_with(envelope.document()));
    assert_eq!(
        params.as_value_bytes(),
        br#"{"name":"echo", "arguments" : {"same":1,"same":2,"nested" : [ true , {"x":"\\u0061"}]}, "_meta" : {"trace":"abc"}}"#
    );
    assert_eq!(
        object_member(&params, "arguments").as_value_bytes(),
        br#"{"same":1,"same":2,"nested" : [ true , {"x":"\\u0061"}]}"#
    );
    assert_eq!(
        object_member(&params, "_meta").as_value_bytes(),
        br#"{"trace":"abc"}"#
    );
}

#[test]
fn response_preserves_schemas_structured_content_resources_prompts_roots_and_extensions() {
    let result = br#"{"tools":[{"inputSchema":{"type":"object","properties":{"deep":{"const":{"x":1}}}},"outputSchema":{"anyOf":[{"type":"string"},{"type":"null"}]}}],"structuredContent":{"same":1,"same":2},"resources":[{"uri":"file:///x","_meta":{"r":1}}],"prompts":[{"name":"p","arguments":[{"name":"a"}]}],"roots":[{"uri":"file:///root"}],"_meta":{"opaque":{"order":[2,1]}},"x-vendor":{"exact" : true}}"#;
    let mut source = br#"{"jsonrpc":"2.0","id":7,"result":"#.to_vec();
    source.extend_from_slice(result);
    source.push(b'}');

    let incoming = codec().decode(source).unwrap();
    let McpIncoming::Response {
        envelope,
        id,
        result: decoded,
    } = incoming
    else {
        panic!("expected response")
    };
    assert_eq!(id.number_value(), Some(7));
    assert_eq!(id.as_bytes(), b"7");
    assert_eq!(decoded.as_value_bytes(), result);
    assert!(decoded.shares_source_with(envelope.document()));
    for name in [
        "tools",
        "structuredContent",
        "resources",
        "prompts",
        "roots",
        "_meta",
        "x-vendor",
    ] {
        let field = object_member(&decoded, name);
        assert!(field.shares_source_with(envelope.document()), "{name}");
    }
}

#[test]
fn error_decodes_only_the_typed_head_and_keeps_data_and_error_object_raw() {
    let source = br#"{"jsonrpc":"2.0","id":"failure","error":{"code":-32602,"message":"Bad \u0069nput","data" : {"same":1,"same":2,"_meta":{"opaque":true}},"x-error-extension":[3,2,1]},"x-envelope-extension":{"kept":true}}"#.to_vec();
    let incoming = codec().decode(source.clone()).unwrap();
    let McpIncoming::Error {
        envelope,
        id: Some(id),
        error,
    } = incoming
    else {
        panic!("expected error")
    };
    assert_eq!(envelope.as_bytes(), source);
    assert_eq!(id.string_value(), Some("failure"));
    assert_eq!(error.code(), -32602);
    assert_eq!(error.message(), "Bad input");
    assert_eq!(
        error.data().unwrap().as_value_bytes(),
        br#"{"same":1,"same":2,"_meta":{"opaque":true}}"#
    );
    assert_eq!(
        error.raw().as_value_bytes(),
        br#"{"code":-32602,"message":"Bad \u0069nput","data" : {"same":1,"same":2,"_meta":{"opaque":true}},"x-error-extension":[3,2,1]}"#
    );
    assert!(error.raw().shares_source_with(envelope.document()));
}

#[test]
fn request_id_forms_remain_exact_and_match_like_the_current_sdk() {
    let request = |raw: &str| {
        let source = format!(r#"{{"jsonrpc":"2.0","id":{raw},"method":"ping"}}"#);
        let McpIncoming::Request { id, .. } = codec().decode(source.into_bytes()).unwrap() else {
            panic!("request expected")
        };
        id
    };
    let response = |raw: &str| {
        let source = format!(r#"{{"jsonrpc":"2.0","id":{raw},"result":{{}}}}"#);
        let McpIncoming::Response { id, .. } = codec().decode(source.into_bytes()).unwrap() else {
            panic!("response expected")
        };
        id
    };

    let numeric = request("17");
    let zero = request("0");
    let text = response(r#""17""#);
    let escaped = response(r#""1\u0037""#);
    let plus = response(r#""+17""#);
    let leading_zero = response(r#""017""#);
    let negative_zero = response(r#""-0""#);
    let many_leading_zeros = response(&format!(r#""{}17""#, "0".repeat(8 * 1024)));
    let overflow = response(r#""9223372036854775808""#);

    assert_eq!(numeric.as_bytes(), b"17");
    assert_eq!(text.as_bytes(), br#""17""#);
    assert_eq!(escaped.as_bytes(), br#""1\u0037""#);
    for id in [&text, &escaped, &plus, &leading_zero, &many_leading_zeros] {
        assert!(numeric.matches_response(id), "response ID: {id:?}");
    }
    assert!(zero.matches_response(&negative_zero));
    assert!(!numeric.matches_response(&overflow));
    assert!(!text.matches_response(&numeric));
}

#[test]
fn numeric_string_id_normalization_charges_its_proportional_scan() {
    let mut budget = JsonBudget::start(&TINY_ID_SCAN_WORK_POLICY, None).unwrap();
    let error = super::codec::decode_i64_string(&"0".repeat(4 * 1024), &mut budget)
        .expect_err("the extra numeric-string scan must consume deterministic work");
    assert!(matches!(
        error,
        McpProtocolError::Json(error)
            if matches!(error.kind, JsonErrorKind::WorkLimitExceeded { .. })
    ));
}

#[test]
fn request_ids_are_semantic_hash_map_keys_without_raw_byte_identity() {
    let decode = |raw: &str| {
        let source = format!(r#"{{"jsonrpc":"2.0","id":{raw},"method":"ping"}}"#);
        let McpIncoming::Request { id, .. } = codec().decode(source.into_bytes()).unwrap() else {
            panic!("request expected")
        };
        id
    };

    let zero = decode("0");
    let negative_zero = decode("-0");
    let text = decode(r#""17""#);
    let escaped = decode(r#""1\u0037""#);
    let numeric = decode("17");

    let mut pending = std::collections::HashMap::new();
    pending.insert(zero, "zero");
    pending.insert(text, "text");
    pending.insert(numeric.clone(), "number");
    assert_eq!(pending.remove(&negative_zero), Some("zero"));
    assert_eq!(pending.remove(&escaped), Some("text"));
    assert_eq!(pending.remove(&numeric), Some("number"));
    assert!(pending.is_empty());
}

#[test]
fn numeric_request_ids_are_exactly_signed_sixty_four_bit_integers() {
    for (raw, expected) in [
        ("-9223372036854775808", i64::MIN),
        ("9223372036854775807", i64::MAX),
        ("-0", 0),
    ] {
        let source = format!(r#"{{"jsonrpc":"2.0","id":{raw},"method":"ping"}}"#);
        let McpIncoming::Request { id, .. } = codec().decode(source.into_bytes()).unwrap() else {
            panic!("request expected")
        };
        assert_eq!(id.number_value(), Some(expected));
        assert_eq!(id.as_bytes(), raw.as_bytes());
    }
    for raw in [
        "-9223372036854775809",
        "9223372036854775808",
        "123456789012345678901",
        "1.0",
        "1e0",
    ] {
        let source = format!(r#"{{"jsonrpc":"2.0","id":{raw},"method":"ping"}}"#);
        assert!(matches!(
            codec().decode(source.into_bytes()),
            Err(McpProtocolError::InvalidField { field: "id" })
        ));
    }
}

#[test]
fn batches_preserve_order_and_each_exact_member_range() {
    let source = include_bytes!("../../tests/fixtures/protocol/batch.json").to_vec();
    let incoming = codec().decode(source.clone()).unwrap();
    let McpIncoming::Batch {
        envelope,
        messages,
        terminal_error,
    } = incoming
    else {
        panic!("batch expected")
    };
    assert!(terminal_error.is_none());
    assert_eq!(envelope.as_bytes(), source);
    assert_eq!(messages.len(), 4);
    assert!(matches!(messages[0], McpIncoming::Notification { .. }));
    assert!(matches!(messages[1], McpIncoming::Response { .. }));
    assert!(matches!(messages[2], McpIncoming::Request { .. }));
    assert!(matches!(messages[3], McpIncoming::Error { .. }));
    assert_eq!(
        messages[1].envelope().as_bytes(),
        br#"{"jsonrpc":"2.0","id":"batch-result","result":{"structuredContent":{"ordered":[3,2,1]},"_meta":{"index":1}}}"#
    );
    assert!(messages.iter().all(|message| {
        message
            .envelope()
            .document()
            .shares_source_with(envelope.document())
    }));
}

#[test]
fn current_rmcp_accepts_every_recorded_single_message_fixture() {
    for fixture in [
        include_str!("../../tests/fixtures/protocol/client-messages.jsonl"),
        include_str!("../../tests/fixtures/protocol/server-messages.jsonl"),
    ] {
        for (index, line) in fixture.lines().enumerate() {
            let rmcp_kind = serde_json::from_str::<ClientJsonRpcMessage>(line)
                .map(|message| client_message_kind(&message))
                .or_else(|_| {
                    serde_json::from_str::<ServerJsonRpcMessage>(line)
                        .map(|message| server_message_kind(&message))
                })
                .unwrap_or_else(|_| panic!("rmcp rejected fixture line {}", index + 1));
            let decoded = codec().decode(line.as_bytes().to_vec()).unwrap();
            assert_eq!(
                incoming_kind(&decoded),
                rmcp_kind,
                "fixture line {}",
                index + 1
            );
        }
    }
}

#[test]
fn current_rmcp_accepts_each_recorded_batch_member() {
    let values: Vec<serde_json::Value> =
        serde_json::from_slice(include_bytes!("../../tests/fixtures/protocol/batch.json")).unwrap();
    for value in values {
        let accepted_by_rmcp = serde_json::from_value::<ClientJsonRpcMessage>(value.clone())
            .is_ok()
            || serde_json::from_value::<ServerJsonRpcMessage>(value).is_ok();
        assert!(accepted_by_rmcp, "rmcp rejected batch member");
    }
    codec()
        .decode(include_bytes!("../../tests/fixtures/protocol/batch.json").to_vec())
        .unwrap();
}

#[test]
fn duplicate_routing_heads_empty_batches_and_nested_batches_are_rejected() {
    assert!(matches!(
        codec().decode(br#"{"jsonrpc":"2.0","id":1,"id":2,"method":"ping"}"#.to_vec()),
        Err(McpProtocolError::DuplicateField { field: "id" })
    ));
    assert!(matches!(
        codec().decode(b"[]".to_vec()),
        Err(McpProtocolError::EmptyBatch)
    ));
    let nested = codec()
        .decode(br#"[[{"jsonrpc":"2.0","id":1,"method":"ping"}]]"#.to_vec())
        .unwrap();
    assert!(matches!(
        nested,
        McpIncoming::Batch {
            messages,
            terminal_error: Some(McpProtocolError::NestedBatch),
            ..
        } if messages.is_empty()
    ));
}

#[test]
fn a_semantically_invalid_batch_member_keeps_only_the_valid_prefix() {
    let source = br#"[
        {"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":1,"progress":1}},
        {"invalid":"private-json-marker"},
        {"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":1,"progress":2}},
        {"jsonrpc":"2.0","id":1,"result":{}}
    ]"#
        .to_vec();
    let incoming = codec().decode(source).unwrap();
    let McpIncoming::Batch {
        messages,
        terminal_error,
        ..
    } = incoming
    else {
        panic!("batch expected")
    };
    assert_eq!(messages.len(), 1);
    assert!(matches!(messages[0], McpIncoming::Notification { .. }));
    assert!(matches!(
        terminal_error,
        Some(McpProtocolError::MissingField { field: "jsonrpc" })
    ));
}

#[test]
fn production_protocol_codec_has_no_rmcp_recursive_dom_or_opaque_numeric_scan() {
    for source in [
        include_str!("codec.rs"),
        include_str!("model.rs"),
        include_str!("mod.rs"),
    ] {
        assert!(!source.contains("rmcp::"));
        assert!(!source.contains("serde_json::"));
        assert!(!source.contains("serde_json::Value"));
        assert!(!source.contains(".as_i64()"));
        assert!(!source.contains("parse::<i64>()"));
    }
}

#[test]
fn standard_policy_admits_at_most_sixteen_mib_per_message() {
    let limits = McpProtocolCodec::standard().limits();
    assert_eq!(limits.message_bytes, 16 * 1024 * 1024);
    assert_eq!(limits.elapsed, Duration::from_secs(30));
}

#[test]
fn over_limit_invalid_and_expired_messages_fail_before_returning_an_envelope() {
    let tiny = McpProtocolCodec::with_policies(McpProtocolPolicies::injected(&TINY_INPUT_POLICY));
    let error = tiny
        .decode(
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"padding":"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"}}"#
                .to_vec(),
        )
        .unwrap_err();
    assert!(matches!(
        error,
        McpProtocolError::Json(ref error)
            if error.kind == JsonErrorKind::InputLimitExceeded {
                policy: "mcp.protocol.tiny-input",
                limit: 64,
            }
    ));
    assert!(matches!(
        codec().decode(br#"{"jsonrpc":"2.0","method":]"#.to_vec()),
        Err(McpProtocolError::Json(_))
    ));
    let expired = codec().with_inherited_deadline(Some(Instant::now()));
    assert!(matches!(
        expired.decode(br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_vec()),
        Err(McpProtocolError::Json(ref error))
            if error.kind == JsonErrorKind::DeadlineExceeded { policy: "mcp.protocol.test" }
    ));
}

#[test]
fn deeply_nested_params_decode_and_drop_on_a_small_stack() {
    let depth = 100_000;
    let mut source =
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"deep","arguments":"#
            .to_vec();
    source.resize(source.len() + depth, b'[');
    source.push(b'0');
    source.resize(source.len() + depth, b']');
    source.extend_from_slice(b"}}");

    std::thread::Builder::new()
        .name("deep-mcp-protocol".to_owned())
        .stack_size(64 * 1024)
        .spawn(move || {
            let incoming = codec().decode(source).unwrap();
            let McpIncoming::Request {
                params: Some(params),
                ..
            } = incoming
            else {
                panic!("request expected")
            };
            assert_eq!(
                object_member(&params, "arguments").root_kind(),
                JsonKind::Array
            );
        })
        .unwrap()
        .join()
        .unwrap();
}
