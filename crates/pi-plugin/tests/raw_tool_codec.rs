#[allow(dead_code)]
#[path = "../src/raw_codec.rs"]
mod raw_codec;

use std::time::{Duration, Instant};

use pi_core::json::{JsonErrorKind, JsonPolicy};
use raw_codec::{
    HostToolFrameClass, RawPresence, RawToolCodec, RawToolPolicies, checked_combined_bytes,
};

static TEST_CONTEXT: JsonPolicy =
    JsonPolicy::new("test context", 64 * 1024, 0, Duration::from_secs(10));
static TEST_PLUGIN_VALUE: JsonPolicy =
    JsonPolicy::new("test plugin value", 512 * 1024, 0, Duration::from_secs(10));
static TEST_OVERHEAD: JsonPolicy =
    JsonPolicy::new("test overhead", 0, 64 * 1024, Duration::from_secs(10));
fn codec() -> RawToolCodec {
    RawToolCodec::for_host(HostToolFrameClass::Standard)
}

#[test]
fn golden_tool_frames_preserve_raw_values_and_member_order() {
    let codec = codec();
    let input = codec
        .parse_argument(br#"  { "n":1e+02, "n":2, "escaped":"a\\nb" }  "#.to_vec())
        .unwrap();
    let context = codec
        .parse_context(br#"{"cwd":"\\/tmp","order":1}"#.to_vec())
        .unwrap();
    let content = codec
        .parse_result_value(br#"[{"type":"text","text":"ok"}]"#.to_vec())
        .unwrap();
    let details = codec
        .parse_result_value(br#" { "z":0, "z":1 } "#.to_vec())
        .unwrap();
    let result = codec
        .parse_result_envelope(
            br#"{"content" : [{"type":"text","text":"ok"}],"details": {"z":0,"z":1},"isError":false}"#
                .to_vec(),
        )
        .unwrap();

    assert_eq!(
        codec.build_prepare(&input, &context).unwrap().as_value_bytes(),
        br#"{"input":{ "n":1e+02, "n":2, "escaped":"a\\nb" },"context":{"cwd":"\\/tmp","order":1}}"#,
    );
    assert_eq!(
        codec.build_execute(&context, &input).unwrap().as_value_bytes(),
        br#"{"context":{"cwd":"\\/tmp","order":1},"input":{ "n":1e+02, "n":2, "escaped":"a\\nb" }}"#,
    );
    assert_eq!(
        codec
            .build_tool_call("call-1", "raw_tool", &input, None)
            .unwrap()
            .as_value_bytes(),
        br#"{"type":"tool_call","toolCallId":"call-1","toolName":"raw_tool","input":{ "n":1e+02, "n":2, "escaped":"a\\nb" }}"#,
    );
    assert_eq!(
        codec
            .build_update(&content, RawPresence::Present(&details))
            .unwrap()
            .as_value_bytes(),
        br#"{"content":[{"type":"text","text":"ok"}],"details":{ "z":0, "z":1 }}"#,
    );
    assert_eq!(
        codec
            .build_tool_result("call-1", "raw_tool", &input, &result)
            .unwrap()
            .as_value_bytes(),
        br#"{"type":"tool_result","toolCallId":"call-1","toolName":"raw_tool","input":{ "n":1e+02, "n":2, "escaped":"a\\nb" },"content" : [{"type":"text","text":"ok"}],"details": {"z":0,"z":1},"isError":false}"#,
    );

    assert_eq!(
        codec
            .build_update(&content, RawPresence::Absent)
            .unwrap()
            .as_value_bytes(),
        br#"{"content":[{"type":"text","text":"ok"}]}"#,
    );
    let null = codec.parse_result_value(b"null".to_vec()).unwrap();
    assert_eq!(
        codec
            .build_update(&content, RawPresence::Present(&null))
            .unwrap()
            .as_value_bytes(),
        br#"{"content":[{"type":"text","text":"ok"}],"details":null}"#,
    );
}

#[test]
fn deep_tool_arguments_are_framed_without_recursive_materialization() {
    const DEPTH: usize = 65_536;
    let codec = codec();
    let mut bytes = Vec::with_capacity(DEPTH * 2 + 7);
    bytes.extend_from_slice(br#"{"x":"#);
    bytes.extend(std::iter::repeat_n(b'[', DEPTH));
    bytes.push(b'0');
    bytes.extend(std::iter::repeat_n(b']', DEPTH));
    bytes.push(b'}');

    let input = codec.parse_argument(bytes.clone()).unwrap();
    let context = codec.parse_context(br#"{"cwd":"/tmp"}"#.to_vec()).unwrap();
    let frame = codec.build_prepare(&input, &context).unwrap();
    assert!(frame.as_value_bytes().starts_with(br#"{"input":{"x":[[["#));
    assert!(
        frame
            .as_value_bytes()
            .ends_with(br#","context":{"cwd":"/tmp"}}"#)
    );
    assert!(
        frame
            .as_value_bytes()
            .windows(bytes.len())
            .any(|window| window == bytes)
    );
}

#[test]
fn host_selected_policy_constants_match_standard_and_codemode_arithmetic() {
    let standard = RawToolCodec::for_host(HostToolFrameClass::Standard).limits();
    assert_eq!(standard.argument_bytes, 64 * 1024 * 1024);
    assert_eq!(standard.result_value_bytes, 64 * 1024 * 1024);
    assert_eq!(standard.result_envelope_bytes, 128 * 1024 * 1024);
    assert_eq!(standard.plugin_value_bytes, 128 * 1024 * 1024);
    assert_eq!(standard.aggregate_frame_bytes, 512 * 1024 * 1024);
    assert_eq!(
        checked_combined_bytes(
            "standard aggregate",
            standard.aggregate_frame_bytes,
            [
                standard.argument_bytes,
                standard.result_envelope_bytes,
                16 * 1024 * 1024,
            ],
        )
        .unwrap(),
        208 * 1024 * 1024,
    );

    let codemode = RawToolCodec::for_host(HostToolFrameClass::CodemodeNested).limits();
    assert_eq!(codemode.argument_bytes, 512 * 1024 * 1024);
    assert_eq!(codemode.result_value_bytes, 512 * 1024 * 1024);
    assert_eq!(codemode.result_envelope_bytes, 512 * 1024 * 1024);
    assert_eq!(codemode.single_input_frame_bytes, 528 * 1024 * 1024);
    assert_eq!(codemode.tool_result_frame_bytes, 1_040 * 1024 * 1024);
    assert_eq!(
        checked_combined_bytes(
            "codemode single",
            codemode.single_input_frame_bytes,
            [codemode.argument_bytes, 16 * 1024 * 1024],
        )
        .unwrap(),
        codemode.single_input_frame_bytes,
    );
    assert_eq!(
        checked_combined_bytes(
            "codemode result",
            codemode.tool_result_frame_bytes,
            [
                codemode.argument_bytes,
                codemode.result_envelope_bytes,
                16 * 1024 * 1024,
            ],
        )
        .unwrap(),
        codemode.tool_result_frame_bytes,
    );
}

#[test]
fn reduced_policies_reject_value_and_combined_frame_limits_before_publication() {
    static TINY_INPUT: JsonPolicy = JsonPolicy::new("tiny input", 8, 0, Duration::from_secs(10));
    static TINY_RESULT: JsonPolicy = JsonPolicy::new("tiny result", 4, 0, Duration::from_secs(10));
    static TINY_RESULT_ENVELOPE: JsonPolicy =
        JsonPolicy::new("tiny result envelope", 64, 0, Duration::from_secs(10));
    static TINY_FRAME: JsonPolicy = JsonPolicy::new("tiny frame", 0, 29, Duration::from_secs(10));
    let tiny = RawToolCodec::with_policies(RawToolPolicies::injected(
        &TINY_INPUT,
        &TINY_RESULT,
        &TINY_RESULT_ENVELOPE,
        &TEST_CONTEXT,
        &TEST_PLUGIN_VALUE,
        &TEST_OVERHEAD,
        &TINY_FRAME,
        &TINY_FRAME,
        &TINY_FRAME,
    ));
    let error = tiny.parse_argument(b"{\"x\":123}".to_vec()).unwrap_err();
    let raw_codec::RawCodecError::Json(error) = error else {
        panic!("input overflow must be a JSON resource error");
    };
    assert_eq!(
        error.kind,
        JsonErrorKind::InputLimitExceeded {
            policy: "tiny input",
            limit: 8,
        }
    );

    let error = tiny
        .parse_result_envelope(br#"{"details":12345}"#.to_vec())
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("tool result details is 5 bytes; limit is 4")
    );

    let input = tiny.parse_argument(b"{\"x\":1}".to_vec()).unwrap();
    let context = codec().parse_context(b"{}".to_vec()).unwrap();
    let error = tiny.build_prepare(&input, &context).unwrap_err();
    assert!(error.to_string().contains("tiny frame"));
    assert!(error.to_string().contains("29"));

    let error = checked_combined_bytes("tiny", 10, [4, 7]).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("tiny frame is 11 bytes; limit is 10")
    );

    assert_eq!(
        checked_combined_bytes("reduced codemode single", 12, [8, 4]).unwrap(),
        12
    );
    assert_eq!(
        checked_combined_bytes("reduced codemode result", 20, [8, 8, 4]).unwrap(),
        20
    );
    assert!(checked_combined_bytes("reduced codemode single", 11, [8, 4]).is_err());
    assert!(checked_combined_bytes("reduced codemode result", 19, [8, 8, 4]).is_err());

    let error = checked_combined_bytes("overflow", u64::MAX, [u64::MAX, 1]).unwrap_err();
    assert!(error.to_string().contains("overflow frame size overflow"));
}

#[test]
fn inherited_deadlines_and_bounded_metadata_apply_to_every_frame_phase() {
    static TINY_OVERHEAD: JsonPolicy =
        JsonPolicy::new("tiny overhead", 0, 48, Duration::from_secs(10));
    static LARGE_FRAME: JsonPolicy =
        JsonPolicy::new("large frame", 0, 1024, Duration::from_secs(10));
    let bounded = RawToolCodec::with_policies(RawToolPolicies::injected(
        &TEST_CONTEXT,
        &TEST_PLUGIN_VALUE,
        &TEST_PLUGIN_VALUE,
        &TEST_CONTEXT,
        &TEST_PLUGIN_VALUE,
        &TINY_OVERHEAD,
        &LARGE_FRAME,
        &LARGE_FRAME,
        &LARGE_FRAME,
    ));
    let input = bounded.parse_argument(b"{}".to_vec()).unwrap();
    let error = bounded
        .build_tool_call(
            "call-id-that-does-not-fit-the-overhead-reserve",
            "tool",
            &input,
            None,
        )
        .unwrap_err();
    assert!(error.to_string().contains("tiny overhead"));

    let ordinary = codec();
    let ordinary_input = ordinary.parse_argument(b"{}".to_vec()).unwrap();
    let ordinary_context = ordinary.parse_context(b"{}".to_vec()).unwrap();
    let expired = codec().with_inherited_deadline(Some(Instant::now()));
    let error = expired
        .build_prepare(&ordinary_input, &ordinary_context)
        .unwrap_err();
    assert!(error.to_string().contains("deadline"));
}

#[test]
fn raw_tool_codec_does_not_materialize_serde_values() {
    let source = include_str!("../src/raw_codec.rs");
    assert!(!source.contains("serde_json::Value"));
    assert!(!source.contains("serde_json::from_"));
    assert!(source.contains("JsonWriter"));
    assert!(source.contains("JsonDocument::parse_owned"));
}
