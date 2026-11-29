#[allow(dead_code)]
#[path = "../src/raw_protocol.rs"]
mod raw_protocol;

use std::time::{Duration, Instant};

use pi_core::json::JsonPolicy;
use raw_protocol::{
    HookSnapshot, RawCallbackPresence, RawCallbackResult, RawInvocationFrameKind,
    RawInvocationKind, RawJsFrameClass, RawJsPolicies, RawJsProtocol,
};

fn protocol() -> RawJsProtocol {
    RawJsProtocol::standard()
}

#[test]
fn golden_frames_cover_prepare_execute_hooks_updates_snapshots_and_provider_hooks() {
    let protocol = protocol();
    let input = protocol
        .parse_value(br#" {"n":1e+02,"n":2,"escaped":"a\\nb"} "#.to_vec())
        .unwrap();
    let context = protocol
        .parse_value(br#"{"cwd":"\\/tmp","workspace":{"root":"/w"}}"#.to_vec())
        .unwrap();
    let content = protocol
        .parse_value(br#"[{"type":"text","text":"ok"}]"#.to_vec())
        .unwrap();
    let details = protocol
        .parse_value(br#"{"ordered":1,"ordered":2}"#.to_vec())
        .unwrap();
    let result = protocol
        .parse_value(
            br#"{"content":[{"type":"text","text":"ok"}],"details":{"ordered":1,"ordered":2},"isError":false}"#
                .to_vec(),
        )
        .unwrap();

    let prepare = protocol.build_prepare_payload(&input, &context).unwrap();
    assert_eq!(
        prepare.as_value_bytes(),
        br#"{"input":{"n":1e+02,"n":2,"escaped":"a\\nb"},"context":{"cwd":"\\/tmp","workspace":{"root":"/w"}}}"#,
    );
    let execute = protocol.build_execute_payload(&context, &input).unwrap();
    assert_eq!(
        execute.as_value_bytes(),
        br#"{"context":{"cwd":"\\/tmp","workspace":{"root":"/w"}},"input":{"n":1e+02,"n":2,"escaped":"a\\nb"}}"#,
    );
    assert_eq!(
        protocol
            .build_tool_call_event("call-1", "raw_tool", &input)
            .unwrap()
            .as_value_bytes(),
        br#"{"type":"tool_call","toolCallId":"call-1","toolName":"raw_tool","input":{"n":1e+02,"n":2,"escaped":"a\\nb"}}"#,
    );
    assert_eq!(
        protocol
            .build_tool_result_event("call-1", "raw_tool", &input, &result)
            .unwrap()
            .as_value_bytes(),
        br#"{"type":"tool_result","toolCallId":"call-1","toolName":"raw_tool","input":{"n":1e+02,"n":2,"escaped":"a\\nb"},"content":[{"type":"text","text":"ok"}],"details":{"ordered":1,"ordered":2},"isError":false}"#,
    );
    assert_eq!(
        protocol
            .build_update(&content, RawCallbackPresence::Present(&details))
            .unwrap()
            .as_value_bytes(),
        br#"{"content":[{"type":"text","text":"ok"}],"details":{"ordered":1,"ordered":2}}"#,
    );
    assert_eq!(
        protocol
            .build_snapshot_request("gen-1", "tool_call")
            .unwrap()
            .as_value_bytes(),
        br#"{"type":"snapshotHooks","generationId":"gen-1","hook":"tool_call"}"#,
    );

    let provider_context = protocol
        .parse_value(
            br#"{"pluginId":"extension","generation":7,"providerId":"openai","modelId":"gpt","cwd":"/w","workspace":{"root":"/w"}}"#
                .to_vec(),
        )
        .unwrap();
    let provider = protocol
        .build_provider_hook(&provider_context, &input)
        .unwrap();
    assert_eq!(
        provider.as_value_bytes(),
        br#"{"hook":"before_provider_request","context":{"pluginId":"extension","generation":7,"providerId":"openai","modelId":"gpt","cwd":"/w","workspace":{"root":"/w"}},"event":{"type":"before_provider_request","payload":{"n":1e+02,"n":2,"escaped":"a\\nb"}}}"#,
    );

    assert_eq!(
        protocol
            .build_invocation(
                "invoke-1",
                "gen-1",
                "prepare-callback",
                RawInvocationKind::ToolPrepareArguments,
                RawInvocationFrameKind::SingleInput,
                &prepare,
            )
            .unwrap()
            .as_value_bytes(),
        br#"{"invocationId":"invoke-1","generationId":"gen-1","callbackId":"prepare-callback","kind":"toolPrepareArguments","payload":{"input":{"n":1e+02,"n":2,"escaped":"a\\nb"},"context":{"cwd":"\\/tmp","workspace":{"root":"/w"}}}}"#,
    );
    assert_eq!(
        protocol
            .build_invocation(
                "invoke-2",
                "gen-1",
                "execute-callback",
                RawInvocationKind::Tool,
                RawInvocationFrameKind::SingleInput,
                &execute,
            )
            .unwrap()
            .as_value_bytes(),
        br#"{"invocationId":"invoke-2","generationId":"gen-1","callbackId":"execute-callback","kind":"tool","payload":{"context":{"cwd":"\\/tmp","workspace":{"root":"/w"}},"input":{"n":1e+02,"n":2,"escaped":"a\\nb"}}}"#,
    );
    let invocation = protocol
        .build_invocation(
            "invoke-3",
            "gen-1",
            "execute-callback",
            RawInvocationKind::Tool,
            RawInvocationFrameKind::SingleInput,
            &execute,
        )
        .unwrap();
    assert_eq!(
        protocol
            .build_invoke_operation(&invocation, RawInvocationFrameKind::SingleInput)
            .unwrap()
            .as_value_bytes(),
        br#"{"type":"invoke","invocation":{"invocationId":"invoke-3","generationId":"gen-1","callbackId":"execute-callback","kind":"tool","payload":{"context":{"cwd":"\\/tmp","workspace":{"root":"/w"}},"input":{"n":1e+02,"n":2,"escaped":"a\\nb"}}}}"#,
    );
}

#[test]
fn callback_undefined_is_absent_but_json_null_is_present() {
    let protocol = protocol();
    let null = protocol.parse_value(b"null".to_vec()).unwrap();

    let absent = protocol
        .encode_callback_result(RawCallbackPresence::Absent)
        .unwrap();
    assert_eq!(absent.as_value_bytes(), b"{}");
    assert!(matches!(
        protocol
            .decode_callback_result(absent.as_document_bytes().to_vec())
            .unwrap(),
        RawCallbackResult::Absent
    ));

    let present = protocol
        .encode_callback_result(RawCallbackPresence::Present(&null))
        .unwrap();
    assert_eq!(present.as_value_bytes(), br#"{"value":null}"#);
    match protocol
        .decode_callback_result(present.as_document_bytes().to_vec())
        .unwrap()
    {
        RawCallbackResult::Present(value) => {
            assert_eq!(value.as_value_bytes(), b"null");
            assert_eq!(value.root_kind(), pi_core::json::JsonKind::Null);
        }
        RawCallbackResult::Absent => panic!("present null must not decode as absence"),
    }

    assert!(
        protocol
            .decode_callback_result(br#"{"vale":42}"#.to_vec())
            .unwrap_err()
            .to_string()
            .contains("callback result")
    );
    assert!(
        protocol
            .decode_callback_result(br#"{"value":42,"extra":1}"#.to_vec())
            .unwrap_err()
            .to_string()
            .contains("callback result")
    );
    assert!(
        protocol
            .decode_callback_result(br#"{"value":1,"value":2}"#.to_vec())
            .unwrap_err()
            .to_string()
            .contains("more than one value")
    );
}

#[test]
fn callback_replacements_retain_duplicate_names_whitespace_and_number_lexemes() {
    let protocol = protocol();
    let raw = br#" { "duplicate" : 1e+02, "duplicate":2, "escaped":"x\\ty" } "#;
    let value = protocol.parse_value(raw.to_vec()).unwrap();
    let frame = protocol
        .encode_callback_result(RawCallbackPresence::Present(&value))
        .unwrap();
    assert_eq!(
        frame.as_value_bytes(),
        br#"{"value":{ "duplicate" : 1e+02, "duplicate":2, "escaped":"x\\ty" }}"#,
    );
    match protocol
        .decode_callback_result(frame.as_document_bytes().to_vec())
        .unwrap()
    {
        RawCallbackResult::Present(decoded) => {
            assert_eq!(decoded.as_value_bytes(), value.as_value_bytes());
        }
        RawCallbackResult::Absent => panic!("callback value disappeared"),
    }
}

#[test]
fn reduced_limits_fail_before_callback_dispatch_and_replacements_are_not_revalidated() {
    static TINY_VALUE: JsonPolicy = JsonPolicy::new("tiny JS value", 4, 0, Duration::from_secs(10));
    static TINY_CONTEXT: JsonPolicy =
        JsonPolicy::new("tiny JS context", 4, 0, Duration::from_secs(10));
    static TINY_OVERHEAD: JsonPolicy =
        JsonPolicy::new("tiny JS overhead", 0, 32, Duration::from_secs(10));
    static TINY_FRAME: JsonPolicy =
        JsonPolicy::new("tiny JS frame", 32, 15, Duration::from_secs(10));
    let tiny = RawJsProtocol::with_policies(RawJsPolicies::injected(
        &TINY_VALUE,
        &TINY_VALUE,
        &TINY_VALUE,
        &TINY_CONTEXT,
        &TINY_OVERHEAD,
        &TINY_FRAME,
        &TINY_FRAME,
        &TINY_FRAME,
    ));
    let error = tiny.parse_value(b"12345".to_vec()).unwrap_err();
    assert!(error.to_string().contains("tiny JS value limit of 4 bytes"));

    let one = tiny.parse_value(b"1".to_vec()).unwrap();
    let two = tiny.parse_value(b"2".to_vec()).unwrap();
    let error = tiny.build_prepare_payload(&one, &two).unwrap_err();
    assert!(error.to_string().contains("tiny JS frame"));
    assert!(error.to_string().contains("15"));

    let protocol = protocol();
    let mut called = false;
    let error = protocol
        .dispatch_callback_result(b"{".to_vec(), |_| called = true)
        .unwrap_err();
    assert!(error.to_string().contains("invalid JSON syntax"));
    assert!(
        !called,
        "malformed frames must fail before callback dispatch"
    );

    let kind = protocol
        .dispatch_callback_result(br#"{"value":42}"#.to_vec(), |result| match result {
            RawCallbackResult::Present(value) => value.root_kind(),
            RawCallbackResult::Absent => panic!("replacement disappeared"),
        })
        .unwrap();
    assert_eq!(kind, pi_core::json::JsonKind::Number);
}

#[test]
fn operation_policies_apply_reduced_codemode_limits_to_complete_outer_frames() {
    let standard = RawJsProtocol::for_host(RawJsFrameClass::Standard).limits();
    assert_eq!(standard.aggregate_frame_bytes, 512 * 1024 * 1024);
    assert_eq!(standard.single_input_frame_bytes, 512 * 1024 * 1024);
    assert_eq!(standard.tool_result_frame_bytes, 512 * 1024 * 1024);
    let codemode = RawJsProtocol::for_host(RawJsFrameClass::CodemodeNested).limits();
    assert_eq!(codemode.aggregate_frame_bytes, 512 * 1024 * 1024);
    assert_eq!(codemode.single_input_frame_bytes, 528 * 1024 * 1024);
    assert_eq!(codemode.tool_result_frame_bytes, 1_040 * 1024 * 1024);

    static ARGUMENT: JsonPolicy =
        JsonPolicy::new("reduced argument", 8, 0, Duration::from_secs(10));
    static VALUE: JsonPolicy = JsonPolicy::new("reduced value", 24, 0, Duration::from_secs(10));
    static RESULT: JsonPolicy = JsonPolicy::new("reduced result", 24, 0, Duration::from_secs(10));
    static CONTEXT: JsonPolicy = JsonPolicy::new("reduced context", 4, 0, Duration::from_secs(10));
    static OVERHEAD: JsonPolicy =
        JsonPolicy::new("reduced overhead", 0, 256, Duration::from_secs(10));
    static AGGREGATE: JsonPolicy =
        JsonPolicy::new("reduced aggregate", 180, 180, Duration::from_secs(10));
    static SINGLE: JsonPolicy =
        JsonPolicy::new("reduced single", 240, 240, Duration::from_secs(10));
    static RESULT_FRAME: JsonPolicy =
        JsonPolicy::new("reduced result frame", 360, 360, Duration::from_secs(10));
    let policies = RawJsPolicies::injected(
        &ARGUMENT,
        &VALUE,
        &RESULT,
        &CONTEXT,
        &OVERHEAD,
        &AGGREGATE,
        &SINGLE,
        &RESULT_FRAME,
    );
    let protocol = RawJsProtocol::with_policies(policies);
    let input = protocol.parse_argument(br#"{"x":1}"#.to_vec()).unwrap();
    let context = protocol.parse_context(b"{}".to_vec()).unwrap();
    let prepare = protocol.build_prepare_payload(&input, &context).unwrap();
    let prepare_invocation = protocol
        .build_invocation(
            "i",
            "g",
            "c",
            RawInvocationKind::ToolPrepareArguments,
            RawInvocationFrameKind::SingleInput,
            &prepare,
        )
        .unwrap();
    let prepare_operation = protocol
        .build_invoke_operation(&prepare_invocation, RawInvocationFrameKind::SingleInput)
        .unwrap();
    assert!(prepare_operation.byte_len() as u64 <= SINGLE.max_output_bytes);

    let result = protocol
        .parse_result_envelope(br#"{"content":[]}"#.to_vec())
        .unwrap();
    let result_payload = protocol
        .build_tool_result_event("c", "t", &input, &result)
        .unwrap();
    let result_invocation = protocol
        .build_invocation(
            "i",
            "g",
            "c",
            RawInvocationKind::AgentHook,
            RawInvocationFrameKind::ToolResult,
            &result_payload,
        )
        .unwrap();
    let result_operation = protocol
        .build_invoke_operation(&result_invocation, RawInvocationFrameKind::ToolResult)
        .unwrap();
    assert!(result_operation.byte_len() as u64 > AGGREGATE.max_output_bytes);
    assert!(result_operation.byte_len() as u64 <= RESULT_FRAME.max_output_bytes);

    let small_single = Box::leak(Box::new(JsonPolicy::new(
        "small outer single",
        prepare_invocation.byte_len() as u64 + 8,
        prepare_invocation.byte_len() as u64 + 8,
        Duration::from_secs(10),
    )));
    let small = RawJsProtocol::with_policies(RawJsPolicies::injected(
        &ARGUMENT,
        &VALUE,
        &RESULT,
        &CONTEXT,
        &OVERHEAD,
        &AGGREGATE,
        small_single,
        &RESULT_FRAME,
    ));
    assert!(
        small
            .build_invoke_operation(&prepare_invocation, RawInvocationFrameKind::SingleInput)
            .unwrap_err()
            .to_string()
            .contains("small outer single")
    );

    let oversized_id = "x".repeat(300);
    let error = protocol
        .build_invocation(
            "i",
            "g",
            &oversized_id,
            RawInvocationKind::Tool,
            RawInvocationFrameKind::Aggregate,
            &prepare,
        )
        .unwrap_err();
    assert!(error.to_string().contains("reduced overhead"));

    let expired = protocol.with_inherited_deadline(Some(Instant::now()));
    let error = expired.build_prepare_payload(&input, &context).unwrap_err();
    assert!(error.to_string().contains("deadline"));
}

#[test]
fn context_and_framing_reserve_is_cumulative_across_the_outer_operation() {
    static ARGUMENT: JsonPolicy =
        JsonPolicy::new("cumulative argument", 8, 0, Duration::from_secs(10));
    static VALUE: JsonPolicy = JsonPolicy::new("cumulative value", 32, 0, Duration::from_secs(10));
    static CONTEXT: JsonPolicy =
        JsonPolicy::new("cumulative context", 4, 0, Duration::from_secs(10));
    static OVERHEAD: JsonPolicy =
        JsonPolicy::new("cumulative overhead", 0, 130, Duration::from_secs(10));
    static FRAME: JsonPolicy =
        JsonPolicy::new("cumulative frame", 512, 512, Duration::from_secs(10));
    let protocol = RawJsProtocol::with_policies(RawJsPolicies::injected(
        &ARGUMENT, &VALUE, &VALUE, &CONTEXT, &OVERHEAD, &FRAME, &FRAME, &FRAME,
    ));
    let input = protocol.parse_argument(br#"{"x":1}"#.to_vec()).unwrap();
    let context = protocol.parse_context(b"{}".to_vec()).unwrap();
    let payload = protocol.build_prepare_payload(&input, &context).unwrap();
    let invocation = protocol
        .build_invocation(
            "i",
            "g",
            "c",
            RawInvocationKind::ToolPrepareArguments,
            RawInvocationFrameKind::SingleInput,
            &payload,
        )
        .unwrap();
    let error = protocol
        .build_invoke_operation(&invocation, RawInvocationFrameKind::SingleInput)
        .unwrap_err();
    assert!(error.to_string().contains("cumulative overhead"));
}

#[test]
fn fixture_pipeline_freezes_phase_order_and_never_revalidates_hook_replacements() {
    let protocol = protocol();
    let original = protocol.parse_value(br#"{"valid":true}"#.to_vec()).unwrap();
    let replacement = protocol.parse_value(b"42".to_vec()).unwrap();
    let mut phases = vec!["prepare"];
    let mut validations = 0;
    let validate = |value: &pi_core::json::JsonDocument, count: &mut usize| {
        *count += 1;
        assert_eq!(value.root_kind(), pi_core::json::JsonKind::Object);
    };
    validate(&original, &mut validations);
    phases.push("validate");

    let prepare_hooks = HookSnapshot::capture(&["prepare-1".into(), "prepare-2".into()]);
    phases.push("prepare-hook-snapshot");
    let mut active = &original;
    prepare_hooks.dispatch(|hook| {
        if hook == "prepare-2" {
            assert_eq!(active.root_kind(), pi_core::json::JsonKind::Number);
        }
        phases.push(match hook {
            "prepare-1" => "prepare-hook-1",
            "prepare-2" => "prepare-hook-2",
            _ => unreachable!(),
        });
        active = &replacement;
    });
    phases.push("execute");
    assert_eq!(active.root_kind(), pi_core::json::JsonKind::Number);

    let result_hooks = HookSnapshot::capture(&["result-1".into(), "result-2".into()]);
    phases.push("result-hook-snapshot");
    result_hooks.dispatch(|hook| {
        phases.push(match hook {
            "result-1" => "result-hook-1",
            "result-2" => "result-hook-2",
            _ => unreachable!(),
        });
    });
    phases.push("persist");

    assert_eq!(
        validations, 1,
        "hook replacements must not be schema-revalidated"
    );
    assert_eq!(
        phases,
        [
            "prepare",
            "validate",
            "prepare-hook-snapshot",
            "prepare-hook-1",
            "prepare-hook-2",
            "execute",
            "result-hook-snapshot",
            "result-hook-1",
            "result-hook-2",
            "persist",
        ]
    );
}

#[test]
fn hook_order_uses_one_immutable_snapshot_per_dispatch() {
    let mut registered = vec!["first".to_string(), "second".to_string()];
    let snapshot = HookSnapshot::capture(&registered);
    registered.remove(0);
    registered.push("third".to_string());

    let mut called = Vec::new();
    snapshot.dispatch(|callback| called.push(callback.to_string()));
    assert_eq!(called, ["first", "second"]);
    assert_eq!(registered, ["second", "third"]);
}

#[test]
fn deep_callback_values_and_protocol_source_are_value_free() {
    const DEPTH: usize = 65_536;
    let protocol = protocol();
    let mut bytes = Vec::with_capacity(DEPTH * 2 + 1);
    bytes.extend(std::iter::repeat_n(b'[', DEPTH));
    bytes.push(b'0');
    bytes.extend(std::iter::repeat_n(b']', DEPTH));
    let value = protocol.parse_value(bytes.clone()).unwrap();
    let frame = protocol
        .encode_callback_result(RawCallbackPresence::Present(&value))
        .unwrap();
    assert!(
        frame
            .as_value_bytes()
            .windows(bytes.len())
            .any(|w| w == bytes)
    );

    let source = include_str!("../src/raw_protocol.rs");
    assert!(!source.contains("serde_json::Value"));
    assert!(!source.contains("serde_json::from_"));
    assert!(
        !source.contains("let raw_result_bytes = members.iter().try_fold"),
        "tool-result member accounting must stay in the budgeted cursor pass"
    );
    assert!(source.contains("JsonDocument::parse_owned"));
    assert!(source.contains("JsonWriter"));
}
