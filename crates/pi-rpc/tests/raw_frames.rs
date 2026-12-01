#![allow(dead_code)]

#[path = "../src/raw_frame.rs"]
mod raw_frame;

use std::io::Cursor;

use raw_frame::{DecodedRpcCommand, RawRpcCodec, RawRpcReader, RawRpcSink, RpcOutputField};
use serde_json::Value;

fn small_codec() -> RawRpcCodec {
    RawRpcCodec::standard()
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
                images.as_ref().unwrap().get().as_bytes(),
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
        br#"{"type":"future_command","id":1e+02,"payload":{"x":1,"x":2}}"#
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
fn publication_barrier_leaves_sink_untouched_for_malformed_frames() {
    let codec = RawRpcCodec::standard();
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
    assert!(sink.frames.is_empty());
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
