#![allow(dead_code)]

#[path = "../src/raw_frame.rs"]
mod raw_frame;

use std::io::Cursor;
use std::time::{Duration, Instant};

use pi_core::json::JsonPolicy;
use raw_frame::{
    DecodedRpcCommand, MIB, RawRpcCodec, RawRpcError, RawRpcPolicies, RawRpcReader, RawRpcSink,
    RpcOutputField,
};
use serde_json::Value;

static SMALL_LINE: JsonPolicy =
    JsonPolicy::new("test.rpc.line", 4096, 4096, Duration::from_secs(5));
static SMALL_DOCUMENT: JsonPolicy =
    JsonPolicy::new("test.rpc.document", 4096, 0, Duration::from_secs(5));
static SMALL_OUTPUT: JsonPolicy =
    JsonPolicy::new("test.rpc.output", 8192, 8192, Duration::from_secs(5));
static TINY_LINE: JsonPolicy =
    JsonPolicy::new("test.rpc.tiny-line", 24, 24, Duration::from_secs(5));
static TINY_DOCUMENT: JsonPolicy =
    JsonPolicy::new("test.rpc.tiny-document", 24, 0, Duration::from_secs(5));
static TINY_OUTPUT: JsonPolicy =
    JsonPolicy::new("test.rpc.tiny-output", 16, 16, Duration::from_secs(5));
static TIGHT_INPUT_WORK: JsonPolicy = JsonPolicy::new(
    "test.rpc.tight-input-work",
    4096,
    4096,
    Duration::from_secs(5),
)
.with_max_work_units(80);
static TIGHT_OUTPUT_WORK: JsonPolicy = JsonPolicy::new(
    "test.rpc.tight-output-work",
    4096,
    4096,
    Duration::from_secs(5),
)
.with_max_work_units(80);

fn small_codec() -> RawRpcCodec {
    RawRpcCodec::with_policies(RawRpcPolicies::injected(
        &SMALL_LINE,
        &SMALL_DOCUMENT,
        &SMALL_OUTPUT,
    ))
}

#[test]
fn input_splits_only_lf_accepts_crlf_and_preserves_string_and_number_ids() {
    let codec = small_codec();
    let input = concat!(
        "{\"type\":\"prompt\",\"id\":\"req\\u002d1\",\"message\":\"left",
        "\u{2028}",
        "right\",\"images\":[{\"future\":{\"dup\":1,\"dup\":2},\"n\":1e+02}]}\r\n",
        " {\"type\":\"future_command\",\"id\":1e+02,\"payload\":{\"x\":1,\"x\":2}} "
    );
    let mut reader = RawRpcReader::new(codec);
    let mut source = Cursor::new(input.as_bytes());

    let prompt = reader.next(&mut source).unwrap().unwrap();
    assert_eq!(prompt.command_type(), "prompt");
    assert_eq!(prompt.id().unwrap().as_bytes(), br#""req\u002d1""#);
    match prompt.command() {
        DecodedRpcCommand::Prompt {
            message,
            images,
            streaming_behavior,
        } => {
            assert_eq!(message, "left\u{2028}right");
            assert_eq!(
                images.as_ref().unwrap().as_value_bytes(),
                br#"[{"future":{"dup":1,"dup":2},"n":1e+02}]"#
            );
            assert!(streaming_behavior.is_none());
        }
        other => panic!("unexpected command: {other:?}"),
    }

    let unknown = reader.next(&mut source).unwrap().unwrap();
    assert_eq!(unknown.command_type(), "future_command");
    assert_eq!(unknown.id().unwrap().as_bytes(), b"1e+02");
    assert!(matches!(unknown.command(), DecodedRpcCommand::Unknown));
    assert_eq!(
        unknown.frame().as_bytes(),
        br#" {"type":"future_command","id":1e+02,"payload":{"x":1,"x":2}} "#
    );
    assert!(reader.next(&mut source).unwrap().is_none());
}

#[test]
fn duplicate_shallow_heads_use_the_last_value_without_touching_unknown_payloads() {
    let codec = small_codec();
    let frame = codec
        .decode_line(
            br#"{"type":"ignored","type":"future","id":"first","id":2e+01,"payload":{"dup":1,"dup":2}}"#
                .to_vec(),
        )
        .unwrap();
    assert_eq!(frame.command_type(), "future");
    assert_eq!(frame.id().unwrap().as_bytes(), b"2e+01");
    assert_eq!(
        frame.frame().as_bytes(),
        br#"{"type":"ignored","type":"future","id":"first","id":2e+01,"payload":{"dup":1,"dup":2}}"#
    );
}

#[derive(Default)]
struct RecordingSink {
    frames: Vec<Vec<u8>>,
}

impl RawRpcSink for RecordingSink {
    fn publish(&mut self, complete_frame: Vec<u8>) {
        self.frames.push(complete_frame);
    }
}

#[test]
fn ordered_publisher_completes_before_one_sink_call_and_matches_current_encoder_bytes() {
    let codec = small_codec();
    let raw = codec
        .parse_value(br#"{"dup":1,"dup":2,"escaped":"\u0061","n":1e+02}"#.to_vec())
        .unwrap();
    let mut sink = RecordingSink::default();
    let mut publisher = codec.publisher(&mut sink);
    publisher
        .publish_fields(&[
            RpcOutputField::String("type", "message_update"),
            RpcOutputField::Raw("message", &raw),
        ])
        .unwrap();
    publisher
        .publish_fields(&[
            RpcOutputField::String("type", "response"),
            RpcOutputField::String("id", "req-1"),
            RpcOutputField::String("command", "get_state"),
            RpcOutputField::Bool("success", true),
            RpcOutputField::Raw("data", &raw),
        ])
        .unwrap();

    let mut legacy_event = serde_json::to_vec(&serde_json::json!({
        "type": "message_update",
        "message": {"dup": 2, "escaped": "a", "n": 100.0}
    }))
    .unwrap();
    legacy_event.push(b'\n');
    assert_eq!(
        serde_json::from_slice::<Value>(&sink.frames[0]).unwrap(),
        serde_json::from_slice::<Value>(&legacy_event).unwrap()
    );
    assert_eq!(
        sink.frames,
        vec![
            br#"{"type":"message_update","message":{"dup":1,"dup":2,"escaped":"\u0061","n":1e+02}}
"#
                .to_vec(),
            br#"{"type":"response","id":"req-1","command":"get_state","success":true,"data":{"dup":1,"dup":2,"escaped":"\u0061","n":1e+02}}
"#
                .to_vec(),
        ]
    );
}

#[test]
fn field_projection_has_exact_byte_and_member_order_parity_with_current_encoder() {
    let codec = small_codec();
    let data = codec.parse_value(br#"{"answer":42}"#.to_vec()).unwrap();
    let mut sink = RecordingSink::default();
    codec
        .publisher(&mut sink)
        .publish_fields(&[
            RpcOutputField::String("type", "response"),
            RpcOutputField::String("id", "req-1"),
            RpcOutputField::String("command", "get_state"),
            RpcOutputField::Bool("success", true),
            RpcOutputField::Raw("data", &data),
        ])
        .unwrap();

    let mut current = serde_json::to_vec(&serde_json::json!({
        "type": "response",
        "id": "req-1",
        "command": "get_state",
        "success": true,
        "data": {"answer": 42}
    }))
    .unwrap();
    current.push(b'\n');
    assert_eq!(sink.frames, vec![current]);
}

#[test]
fn publication_barrier_leaves_sink_untouched_for_every_prepublication_failure() {
    let codec = RawRpcCodec::with_policies(RawRpcPolicies::injected(
        &TINY_LINE,
        &TINY_DOCUMENT,
        &TINY_OUTPUT,
    ));
    let mut source = Cursor::new(
        br#"{"type":"get_state"}xx
"#,
    );
    let mut reader = RawRpcReader::new(codec);
    assert!(reader.next(&mut source).is_err());

    let mut sink = RecordingSink::default();
    let mut publisher = codec.publisher(&mut sink);
    assert!(
        publisher
            .publish_bytes(br#"{"invalid":}"#.to_vec())
            .is_err()
    );
    assert!(
        publisher
            .publish_fields(&[RpcOutputField::Number("id", "01")])
            .is_err()
    );
    assert!(
        publisher
            .publish_fields(&[RpcOutputField::String("type", "event")])
            .is_err()
    );
    assert!(sink.frames.is_empty());

    assert!(matches!(
        codec.checked_frame_bytes("rpc output", [u64::MAX, 1]),
        Err(RawRpcError::SizeOverflow { .. })
    ));
}

#[test]
fn deep_rpc_values_are_copied_without_recursive_materialization() {
    let codec = RawRpcCodec::standard();
    let depth = 65_536;
    let mut bytes = vec![b'['; depth];
    bytes.extend_from_slice(b"-0.0e+00");
    bytes.extend(std::iter::repeat_n(b']', depth));
    let deep = codec.parse_value(bytes.clone()).unwrap();
    let mut sink = RecordingSink::default();
    codec
        .publisher(&mut sink)
        .publish_fields(&[
            RpcOutputField::String("type", "message_update"),
            RpcOutputField::Raw("message", &deep),
        ])
        .unwrap();
    let complete = &sink.frames[0];
    let prefix = br#"{"type":"message_update","message":"#;
    assert!(complete.starts_with(prefix));
    assert_eq!(&complete[prefix.len()..complete.len() - 2], bytes);
    assert!(complete.ends_with(b"}\n"));
}

#[test]
fn extended_oracle_fixtures_freeze_tool_and_last_text_frame_bytes() {
    let codec = RawRpcCodec::standard();

    let tools: Value = serde_json::from_str(include_str!("fixtures/rpc-tool-events.json")).unwrap();
    let tool = &tools["rawFrames"][0];
    let args = codec
        .parse_value(tool["args"].as_str().unwrap().as_bytes().to_vec())
        .unwrap();
    let partial = codec
        .parse_value(tool["partialResult"].as_str().unwrap().as_bytes().to_vec())
        .unwrap();
    let mut sink = RecordingSink::default();
    codec
        .publisher(&mut sink)
        .publish_fields(&[
            RpcOutputField::String("type", tool["type"].as_str().unwrap()),
            RpcOutputField::String("toolCallId", tool["toolCallId"].as_str().unwrap()),
            RpcOutputField::Raw("args", &args),
            RpcOutputField::Raw("partialResult", &partial),
        ])
        .unwrap();
    assert_eq!(
        sink.frames[0],
        tool["expectedLine"].as_str().unwrap().as_bytes()
    );

    let last_text: Value =
        serde_json::from_str(include_str!("fixtures/rpc-last-text.json")).unwrap();
    let last = &last_text["rawFrames"][0];
    let id = codec
        .parse_value(last["id"].as_str().unwrap().as_bytes().to_vec())
        .unwrap();
    let result = codec
        .parse_value(last["result"].as_str().unwrap().as_bytes().to_vec())
        .unwrap();
    codec
        .publisher(&mut sink)
        .publish_fields(&[
            RpcOutputField::String("type", "response"),
            RpcOutputField::Raw("id", &id),
            RpcOutputField::String("command", "get_last_assistant_text"),
            RpcOutputField::Bool("success", true),
            RpcOutputField::Raw("data", &result),
        ])
        .unwrap();
    assert_eq!(
        sink.frames[1],
        last["expectedLine"].as_str().unwrap().as_bytes()
    );
}

#[test]
fn input_and_output_phases_share_work_and_inherited_deadlines() {
    let codec = RawRpcCodec::with_policies(RawRpcPolicies::injected(
        &TIGHT_INPUT_WORK,
        &SMALL_DOCUMENT,
        &TIGHT_OUTPUT_WORK,
    ));
    let mut reader = RawRpcReader::new(codec);
    let mut source = Cursor::new(b"{\"type\":\"get_state\"}\n".as_slice());
    assert!(reader.next(&mut source).is_err());

    let mut sink = RecordingSink::default();
    let mut publisher = codec.publisher(&mut sink);
    assert!(
        publisher
            .publish_bytes(br#"{"type":"event","payload":"12345678901234567890"}"#.to_vec())
            .is_err()
    );
    assert!(sink.frames.is_empty());

    let expired = RawRpcCodec::standard().with_inherited_deadline(Some(Instant::now()));
    let mut reader = RawRpcReader::new(expired);
    let mut source = Cursor::new(b"{\"type\":\"get_state\"}\n".as_slice());
    assert!(reader.next(&mut source).is_err());
    let mut publisher = expired.publisher(&mut sink);
    assert!(
        publisher
            .publish_fields(&[RpcOutputField::String("type", "event")])
            .is_err()
    );
    assert!(sink.frames.is_empty());
}

#[test]
fn task6_rpc_compatibility_does_not_hide_projection_failure_or_add_a_depth_cap() {
    let source = include_str!("../src/json_wire.rs");
    assert!(!source.contains("RPC_SESSION_JSON_MAX_DEPTH"));
    assert!(!source.contains("to_message_with_max_depth(record.timestamp_ms"));
    assert!(!source.contains(".ok()\n                .and_then"));
}

#[test]
fn standard_rpc_limits_are_64_mib_physical_input_and_512_mib_complete_output() {
    let limits = RawRpcCodec::standard().limits();
    assert_eq!(limits.physical_input_line_bytes, 64 * MIB);
    assert_eq!(limits.output_frame_bytes, 512 * MIB);
}

#[test]
fn raw_rpc_codec_has_no_generic_value_bridge() {
    let source = include_str!("../src/raw_frame.rs");
    assert!(!source.contains("serde_json::Value"));
    assert!(!source.contains("serde_json::from_"));
}
