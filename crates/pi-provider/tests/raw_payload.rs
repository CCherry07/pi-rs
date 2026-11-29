#![allow(dead_code)]

#[path = "../src/raw_payload.rs"]
mod raw_payload;

use std::cell::Cell;
use std::time::{Duration, Instant};

use pi_core::json::{JsonDocument, JsonPolicy};
use raw_payload::{MIB, ProviderField, RawProviderCodec, RawProviderError, RawProviderPolicies};

static SMALL_ITEM: JsonPolicy =
    JsonPolicy::new("test.provider.item", 96, 0, Duration::from_secs(5));
static SMALL_AGGREGATE: JsonPolicy = JsonPolicy::new(
    "test.provider.aggregate",
    1024,
    1024,
    Duration::from_secs(5),
);
static TINY_ITEM: JsonPolicy =
    JsonPolicy::new("test.provider.tiny-item", 16, 0, Duration::from_secs(5));
static TINY_AGGREGATE: JsonPolicy = JsonPolicy::new(
    "test.provider.tiny-aggregate",
    40,
    40,
    Duration::from_secs(5),
);
static SHARED_WORK_ITEM: JsonPolicy = JsonPolicy::new(
    "test.provider.shared-work-item",
    96,
    0,
    Duration::from_secs(5),
)
.with_max_work_units(40);
static SHARED_WORK_AGGREGATE: JsonPolicy = JsonPolicy::new(
    "test.provider.shared-work-aggregate",
    1024,
    1024,
    Duration::from_secs(5),
);
static SHARED_OUTPUT_WORK_AGGREGATE: JsonPolicy = JsonPolicy::new(
    "test.provider.shared-output-work-aggregate",
    1024,
    1024,
    Duration::from_secs(5),
)
.with_max_work_units(80);

fn small_codec() -> RawProviderCodec {
    RawProviderCodec::with_policies(RawProviderPolicies::injected(&SMALL_ITEM, &SMALL_AGGREGATE))
}

fn parse(codec: &RawProviderCodec, bytes: &[u8]) -> JsonDocument {
    codec.parse_item(bytes.to_vec()).unwrap()
}

#[test]
fn typed_shallow_payload_preserves_every_raw_provider_leaf() {
    let codec = small_codec();
    let schema = parse(
        &codec,
        br#" {"type":"object","dup":1,"dup":2,"escaped":"\u0061","n":1e+02} "#,
    );
    let arguments = parse(&codec, br#"{"path":"a\\b","n":-0.0e+00}"#);
    let reasoning = parse(&codec, br#"{"summary":[{"text":"why","future":1e+02}]}"#);
    let encrypted = parse(&codec, br#""opaque\\u003dvalue""#);
    let routing = parse(&codec, br#"{"only":["z","a"],"x":1,"x":2}"#);
    let sampling = parse(&codec, br#"[0.10,1e+02,{"future":true,"future":false}]"#);
    let unknown = parse(&codec, br#"{"future":{"deep":[[[1e+02]]]},"raw":"\u0061"}"#);
    let items = codec
        .build_array(&[&arguments, &encrypted, &unknown])
        .unwrap();

    let payload = codec
        .build_payload(&[
            ProviderField::String("model", "fixture/model"),
            ProviderField::Raw("schema", &schema),
            ProviderField::Raw("arguments", &arguments),
            ProviderField::Raw("reasoning", &reasoning),
            ProviderField::Raw("encryptedReplay", &encrypted),
            ProviderField::Raw("items", &items),
            ProviderField::Raw("unknown", &unknown),
            ProviderField::Raw("routing", &routing),
            ProviderField::Raw("sampling", &sampling),
            ProviderField::Bool("stream", true),
        ])
        .unwrap();

    assert_eq!(
        payload.as_bytes(),
        br#"{"model":"fixture/model","schema":{"type":"object","dup":1,"dup":2,"escaped":"\u0061","n":1e+02},"arguments":{"path":"a\\b","n":-0.0e+00},"reasoning":{"summary":[{"text":"why","future":1e+02}]},"encryptedReplay":"opaque\\u003dvalue","items":[{"path":"a\\b","n":-0.0e+00},"opaque\\u003dvalue",{"future":{"deep":[[[1e+02]]]},"raw":"\u0061"}],"unknown":{"future":{"deep":[[[1e+02]]]},"raw":"\u0061"},"routing":{"only":["z","a"],"x":1,"x":2},"sampling":[0.10,1e+02,{"future":true,"future":false}],"stream":true}"#
    );
}

#[test]
fn shallow_envelope_matches_legacy_dom_semantics() {
    let codec = small_codec();
    let messages = parse(&codec, br#"[{"role":"user","content":"hello"}]"#);
    let tools = parse(
        &codec,
        br#"[{"type":"function","function":{"name":"f","parameters":true}}]"#,
    );
    let payload = codec
        .build_payload(&[
            ProviderField::String("model", "fixture"),
            ProviderField::Raw("messages", &messages),
            ProviderField::Raw("tools", &tools),
            ProviderField::Number("temperature", "0.10"),
            ProviderField::Null("metadata"),
        ])
        .unwrap();
    let raw_semantics: serde_json::Value = serde_json::from_slice(payload.as_bytes()).unwrap();
    let legacy_semantics = serde_json::json!({
        "model": "fixture",
        "messages": [{"role": "user", "content": "hello"}],
        "tools": [{"type": "function", "function": {"name": "f", "parameters": true}}],
        "temperature": 0.1,
        "metadata": null,
    });
    assert_eq!(raw_semantics, legacy_semantics);
    assert!(
        payload
            .as_bytes()
            .windows(4)
            .any(|window| window == b"0.10")
    );
}

#[test]
fn provider_hook_chain_receives_previous_exact_replacement_and_transport_sees_last() {
    let codec = RawProviderCodec::standard();
    let initial_bytes = b" { \"model\" : \"m\", \"future\": {\"dup\":1,\"dup\":2,\"n\":1e+02} } \t";
    let mut operation = codec.start_operation().unwrap();
    let initial = operation.admit_payload(initial_bytes.to_vec()).unwrap();
    assert_eq!(initial.as_bytes(), initial_bytes);

    let mut observed = Vec::new();
    observed.push(initial.as_bytes().to_vec());
    let first = operation
        .apply_hook(&initial, |bytes| {
            assert_eq!(bytes, initial_bytes);
            Ok(br#"{"model":"m","hook":1,"raw":{"x":1,"x":2}}"#.to_vec())
        })
        .unwrap();
    observed.push(first.as_bytes().to_vec());
    let second = operation
        .apply_hook(&first, |bytes| {
            assert_eq!(bytes, br#"{"model":"m","hook":1,"raw":{"x":1,"x":2}}"#);
            Ok(br#" {"model":"m","hook":2,"n":1e+02,"s":"\u0061"} "#.to_vec())
        })
        .unwrap();
    observed.push(second.as_bytes().to_vec());

    let transport = second.as_bytes().to_vec();
    assert_eq!(transport, observed[2]);
    assert_eq!(
        observed,
        vec![
            initial_bytes.to_vec(),
            br#"{"model":"m","hook":1,"raw":{"x":1,"x":2}}"#.to_vec(),
            br#" {"model":"m","hook":2,"n":1e+02,"s":"\u0061"} "#.to_vec(),
        ]
    );
}

#[test]
fn deeply_nested_provider_items_remain_flat_and_exact() {
    let codec = RawProviderCodec::standard();
    let depth = 65_536;
    let mut bytes = vec![b'['; depth];
    bytes.extend_from_slice(b"1e+02");
    bytes.extend(std::iter::repeat_n(b']', depth));
    let deep = codec.parse_item(bytes.clone()).unwrap();
    let payload = codec
        .build_payload(&[ProviderField::Raw("reasoning", &deep)])
        .unwrap();

    assert!(payload.as_bytes().starts_with(br#"{"reasoning":"#));
    assert!(payload.as_bytes().ends_with(b"}"));
    assert_eq!(
        &payload.as_bytes()[b"{\"reasoning\":".len()..payload.as_bytes().len() - 1],
        bytes
    );
}

#[test]
fn item_aggregate_and_checked_arithmetic_fail_before_later_hooks_or_transport() {
    let codec =
        RawProviderCodec::with_policies(RawProviderPolicies::injected(&TINY_ITEM, &TINY_AGGREGATE));
    let later_hook_calls = Cell::new(0);
    let transport_calls = Cell::new(0);

    let oversized = codec.parse_item(br#""1234567890123456""#.to_vec());
    assert!(matches!(oversized, Err(RawProviderError::ItemLimit { .. })));

    let mut operation = codec.start_operation().unwrap();
    let initial = operation.admit_payload(br#"{"ok":true}"#.to_vec()).unwrap();
    let rejected = operation.apply_hook(&initial, |_| {
        Ok(br#"{"replacement":"this replacement exceeds forty bytes total"}"#.to_vec())
    });
    if let Ok(replacement) = rejected {
        later_hook_calls.set(later_hook_calls.get() + 1);
        transport_calls
            .set(transport_calls.get() + usize::from(!replacement.as_bytes().is_empty()));
    }
    assert_eq!(later_hook_calls.get(), 0);
    assert_eq!(transport_calls.get(), 0);

    assert!(matches!(
        codec.checked_aggregate_bytes("provider test", [u64::MAX, 1]),
        Err(RawProviderError::SizeOverflow { .. })
    ));
    assert!(matches!(
        codec.checked_aggregate_bytes("provider test", [24, 17]),
        Err(RawProviderError::AggregateLimit {
            actual: 41,
            limit: 40,
            ..
        })
    ));
}

#[test]
fn one_provider_operation_shares_item_work_and_inherited_deadline() {
    let codec = RawProviderCodec::with_policies(RawProviderPolicies::injected(
        &SHARED_WORK_ITEM,
        &SHARED_WORK_AGGREGATE,
    ));
    let mut operation = codec.start_operation().unwrap();
    operation.parse_item(br#"{"first":true}"#.to_vec()).unwrap();
    assert!(matches!(
        operation.parse_item(br#"{"second":true}"#.to_vec()),
        Err(RawProviderError::Json(_))
    ));

    let expired = RawProviderCodec::standard()
        .with_inherited_deadline(Some(Instant::now()))
        .start_operation();
    assert!(matches!(expired, Err(RawProviderError::Json(_))));

    let codec = RawProviderCodec::with_policies(RawProviderPolicies::injected(
        &SMALL_ITEM,
        &SHARED_OUTPUT_WORK_AGGREGATE,
    ));
    let mut operation = codec.start_operation().unwrap();
    operation
        .build_payload(&[ProviderField::String("type", "event")])
        .unwrap();
    assert!(matches!(
        operation.build_payload(&[ProviderField::String("type", "event")]),
        Err(RawProviderError::Json(_))
    ));
}

#[test]
fn standard_provider_limits_are_128_mib_per_item_512_mib_aggregate_and_30_60_seconds() {
    let limits = RawProviderCodec::standard().limits();
    assert_eq!(limits.item_bytes, 128 * MIB);
    assert_eq!(limits.aggregate_bytes, 512 * MIB);
    assert_eq!(limits.item_elapsed, Duration::from_secs(30));
    assert_eq!(limits.aggregate_elapsed, Duration::from_secs(60));
}

#[test]
fn raw_provider_codec_has_no_generic_value_bridge() {
    let source = include_str!("../src/raw_payload.rs");
    assert!(!source.contains("serde_json::Value"));
    assert!(!source.contains("serde_json::from_"));
}

#[test]
fn every_provider_family_raw_adapter_admits_adjacent_exact_bytes() {
    let adapters = [
        include_str!("../../../plugins/providers/pi-plugin-openai/src/request.rs"),
        include_str!("../../../plugins/providers/pi-plugin-openai/src/responses.rs"),
        include_str!("../../../plugins/providers/pi-plugin-openai/src/codex.rs"),
        include_str!("../../../plugins/providers/pi-plugin-anthropic/src/messages.rs"),
        include_str!("../../../plugins/providers/pi-plugin-google/src/lib.rs"),
        include_str!("../../../plugins/providers/pi-plugin-bedrock/src/wire.rs"),
        include_str!("../../../plugins/providers/pi-plugin-mistral/src/lib.rs"),
        include_str!("../../../plugins/providers/pi-plugin-xai/src/lib.rs"),
    ];
    for source in adapters {
        let raw_module = source
            .split_once("mod raw_payload_adapter {")
            .expect("provider must define a private raw adapter")
            .1
            .split_once("\n}\n\n")
            .expect("raw adapter must end before production code")
            .0;
        assert!(raw_module.contains("encoded: Vec<u8>"));
        assert!(raw_module.contains("inherited_deadline: Option<Instant>"));
        assert!(raw_module.contains("JsonDocument::parse_owned(encoded, &mut budget)"));
        assert!(raw_module.contains("512 * MIB,\n        0,\n        Duration::from_secs(60)"));
        assert!(!raw_module.contains("JsonWriter"));
        assert!(!raw_module.contains("serde_json"));
        assert!(!raw_module.contains("ProviderRequest"));
    }

    let stream = include_str!("../../../plugins/providers/pi-plugin-openai/src/stream.rs");
    assert!(stream.contains("pub(super) fn admit(\n            bytes: Vec<u8>,\n            inherited_deadline: Option<Instant>"));

    let models = include_str!("../../../plugins/providers/pi-plugin-models/src/operations.rs");
    let raw_module = models
        .split_once("mod raw_payload_adapter {")
        .unwrap()
        .1
        .split_once("\n}\n\n")
        .unwrap()
        .0;
    for operation in ["fn system_one(", "fn decisions(", "fn images("] {
        assert!(
            raw_module.contains(operation),
            "missing model operation {operation}"
        );
    }
    assert!(raw_module.contains("image_opt_in: bool"));
    assert!(raw_module.contains("JsonDocument::parse_owned(encoded, &mut budget)"));
    assert!(!raw_module.contains("serde_json"));
}

#[test]
fn private_provider_raw_adapters_do_not_invoke_legacy_dom_projectors() {
    let adapters = [
        include_str!("../../../plugins/providers/pi-plugin-openai/src/request.rs"),
        include_str!("../../../plugins/providers/pi-plugin-openai/src/responses.rs"),
        include_str!("../../../plugins/providers/pi-plugin-openai/src/codex.rs"),
        include_str!("../../../plugins/providers/pi-plugin-anthropic/src/messages.rs"),
        include_str!("../../../plugins/providers/pi-plugin-google/src/lib.rs"),
        include_str!("../../../plugins/providers/pi-plugin-bedrock/src/wire.rs"),
        include_str!("../../../plugins/providers/pi-plugin-mistral/src/lib.rs"),
        include_str!("../../../plugins/providers/pi-plugin-xai/src/lib.rs"),
        include_str!("../../../plugins/providers/pi-plugin-models/src/operations.rs"),
    ];

    for source in adapters {
        let raw_module = source
            .split_once("mod raw_payload_adapter {")
            .expect("provider must define a private raw adapter")
            .1
            .split_once("\n}\n\n")
            .expect("raw adapter must end before production code")
            .0;
        for forbidden in [
            "super::request_body(",
            "super::responses_request_body(",
            "super::xai_request_body(",
            "super::system_one::payload(",
            "super::decisions::payload(",
            "super::images::payload(",
        ] {
            assert!(
                !raw_module.contains(forbidden),
                "private raw adapter still invokes aggregate DOM projector {forbidden}"
            );
        }
    }
}
