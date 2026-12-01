#[allow(dead_code)]
#[path = "../src/raw_protocol.rs"]
mod raw_protocol;

use std::sync::Arc;

use pi_core::json::raw_value_kind;
use raw_protocol::{
    HookSnapshot, RawCallbackPresence, RawCallbackResult, RawInvocationFrameKind,
    RawInvocationKind, RawJsProtocol,
};
use serde_json::value::RawValue;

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
            .decode_callback_result(absent.as_value_bytes().to_vec())
            .unwrap(),
        RawCallbackResult::Absent
    ));

    let present = protocol
        .encode_callback_result(RawCallbackPresence::Present(&null))
        .unwrap();
    assert_eq!(present.as_value_bytes(), br#"{"value":null}"#);
    match protocol
        .decode_callback_result(present.as_value_bytes().to_vec())
        .unwrap()
    {
        RawCallbackResult::Present(value) => {
            assert_eq!(value.get().as_bytes(), b"null");
            assert_eq!(raw_value_kind(&value), pi_core::json::JsonKind::Null);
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
        .decode_callback_result(frame.as_value_bytes().to_vec())
        .unwrap()
    {
        RawCallbackResult::Present(decoded) => {
            assert_eq!(decoded.get().as_bytes(), value.get().as_bytes());
        }
        RawCallbackResult::Absent => panic!("callback value disappeared"),
    }
}

#[test]
fn malformed_callback_results_fail_before_dispatch() {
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
            RawCallbackResult::Present(value) => raw_value_kind(&value),
            RawCallbackResult::Absent => panic!("replacement disappeared"),
        })
        .unwrap();
    assert_eq!(kind, pi_core::json::JsonKind::Number);
}

#[test]
fn fixture_pipeline_freezes_phase_order_and_never_revalidates_hook_replacements() {
    let protocol = protocol();
    let original = protocol.parse_value(br#"{"valid":true}"#.to_vec()).unwrap();
    let replacement = protocol.parse_value(b"42".to_vec()).unwrap();
    let mut phases = vec!["prepare"];
    let mut validations = 0;
    let validate = |value: &Arc<RawValue>, count: &mut usize| {
        *count += 1;
        assert_eq!(raw_value_kind(value), pi_core::json::JsonKind::Object);
    };
    validate(&original, &mut validations);
    phases.push("validate");

    let prepare_hooks = HookSnapshot::capture(&["prepare-1".into(), "prepare-2".into()]);
    phases.push("prepare-hook-snapshot");
    let mut active = &original;
    prepare_hooks.dispatch(|hook| {
        if hook == "prepare-2" {
            assert_eq!(raw_value_kind(active), pi_core::json::JsonKind::Number);
        }
        phases.push(match hook {
            "prepare-1" => "prepare-hook-1",
            "prepare-2" => "prepare-hook-2",
            _ => unreachable!(),
        });
        active = &replacement;
    });
    phases.push("execute");
    assert_eq!(raw_value_kind(active), pi_core::json::JsonKind::Number);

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
    assert!(
        !source.contains("let raw_result_bytes = members.iter().try_fold"),
        "tool-result member accounting must stay in the budgeted cursor pass"
    );
    assert!(source.contains("parse_raw_value"));
}
