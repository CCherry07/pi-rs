use serde_json::value::RawValue;
use std::sync::Arc;

use pi_core::json::JsonKind;
use rmcp::model::{ClientJsonRpcMessage, ServerJsonRpcMessage};

use super::*;

fn codec() -> McpProtocolCodec {
    McpProtocolCodec::standard()
}

fn object_member(document: &Arc<RawValue>, expected: &str) -> Arc<RawValue> {
    for (name, value) in crate::wire::raw_members(document).unwrap() {
        if name == expected {
            return value;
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

    assert_eq!(envelope.as_bytes(), &source[4..source.len() - 2]);
    assert_eq!(method, "tools/call");
    assert_eq!(id.kind(), JsonKind::String);
    assert_eq!(id.string_value(), Some("req-1"));
    assert_eq!(id.as_bytes(), br#""req\u002d1""#);
    assert_eq!(
        params.get().as_bytes(),
        br#"{"name":"echo", "arguments" : {"same":1,"same":2,"nested" : [ true , {"x":"\\u0061"}]}, "_meta" : {"trace":"abc"}}"#
    );
    assert_eq!(
        object_member(&params, "arguments").get().as_bytes(),
        br#"{"same":1,"same":2,"nested" : [ true , {"x":"\\u0061"}]}"#
    );
    assert_eq!(
        object_member(&params, "_meta").get().as_bytes(),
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
        envelope: _,
        id,
        result: decoded,
    } = incoming
    else {
        panic!("expected response")
    };
    assert_eq!(id.number_value(), Some(7));
    assert_eq!(id.as_bytes(), b"7");
    assert_eq!(decoded.get().as_bytes(), result);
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
        assert!(!field.get().is_empty(), "{name}");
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
        error.data().unwrap().get().as_bytes(),
        br#"{"same":1,"same":2,"_meta":{"opaque":true}}"#
    );
    assert_eq!(
        error.raw().get().as_bytes(),
        br#"{"code":-32602,"message":"Bad \u0069nput","data" : {"same":1,"same":2,"_meta":{"opaque":true}},"x-error-extension":[3,2,1]}"#
    );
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
    let source = include_bytes!("../../../tests/fixtures/protocol/batch.json").to_vec();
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
    assert_eq!(envelope.as_bytes(), &source[..source.len() - 1]);
    assert_eq!(messages.len(), 4);
    assert!(matches!(messages[0], McpIncoming::Notification { .. }));
    assert!(matches!(messages[1], McpIncoming::Response { .. }));
    assert!(matches!(messages[2], McpIncoming::Request { .. }));
    assert!(matches!(messages[3], McpIncoming::Error { .. }));
    assert_eq!(
        messages[1].envelope().as_bytes(),
        br#"{"jsonrpc":"2.0","id":"batch-result","result":{"structuredContent":{"ordered":[3,2,1]},"_meta":{"index":1}}}"#
    );
}

#[test]
fn current_rmcp_accepts_every_recorded_single_message_fixture() {
    for fixture in [
        include_str!("../../../tests/fixtures/protocol/client-messages.jsonl"),
        include_str!("../../../tests/fixtures/protocol/server-messages.jsonl"),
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
    let values: Vec<serde_json::Value> = serde_json::from_slice(include_bytes!(
        "../../../tests/fixtures/protocol/batch.json"
    ))
    .unwrap();
    for value in values {
        let accepted_by_rmcp = serde_json::from_value::<ClientJsonRpcMessage>(value.clone())
            .is_ok()
            || serde_json::from_value::<ServerJsonRpcMessage>(value).is_ok();
        assert!(accepted_by_rmcp, "rmcp rejected batch member");
    }
    codec()
        .decode(include_bytes!("../../../tests/fixtures/protocol/batch.json").to_vec())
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
fn invalid_messages_fail_before_returning_an_envelope() {
    assert!(matches!(
        codec().decode(br#"{"jsonrpc":"2.0","method":]"#.to_vec()),
        Err(McpProtocolError::Json(_))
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
                crate::wire::raw_kind(&object_member(&params, "arguments")),
                JsonKind::Array
            );
        })
        .unwrap()
        .join()
        .unwrap();
}
