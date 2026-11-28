use std::time::Duration;

use pi_core::json::{JsonBudget, JsonBuffer, JsonDocument, JsonPolicy};

static LIFECYCLE_POLICY: JsonPolicy = JsonPolicy::new(
    "test.lifecycle",
    4 * 1024 * 1024,
    4 * 1024 * 1024,
    Duration::from_secs(30),
);

fn nested_arrays(depth: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(depth * 2 + 1);
    bytes.resize(depth, b'[');
    bytes.push(b'0');
    bytes.resize(depth * 2 + 1, b']');
    bytes
}

fn parse_owned(bytes: Vec<u8>) -> JsonDocument {
    let mut budget = JsonBudget::start(&LIFECYCLE_POLICY, None).unwrap();
    JsonDocument::parse_owned(bytes, &mut budget).unwrap()
}

#[test]
fn final_owner_drop_is_depth_independent() {
    let document = parse_owned(nested_arrays(100_000));
    let clone = document.clone();
    drop(document);

    std::thread::Builder::new()
        .name("deep-json-final-drop".to_string())
        .stack_size(64 * 1024)
        .spawn(move || drop(clone))
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn clone_only_shares_flat_storage() {
    let document = parse_owned(nested_arrays(100_000));
    let clone = document.clone();

    assert!(document.shares_source_with(&clone));
    assert_eq!(
        document.as_document_bytes().as_ptr(),
        clone.as_document_bytes().as_ptr()
    );
    assert!(document.wire_eq(&clone));

    let debug = format!("{document:?}");
    assert!(debug.contains("JsonDocument"));
    assert!(debug.contains("Array"));
    assert!(!debug.contains("[[[[[[[["));
}

#[test]
fn shared_ranges_retain_one_flat_source() {
    let source = JsonBuffer::from_vec(br#" [0] {"answer":42} "#.to_vec());
    let mut first_budget = JsonBudget::start(&LIFECYCLE_POLICY, None).unwrap();
    let first = JsonDocument::parse_shared_range(source.clone(), 0..5, &mut first_budget).unwrap();
    let mut second_budget = JsonBudget::start(&LIFECYCLE_POLICY, None).unwrap();
    let second = JsonDocument::parse_shared_range(source, 5..19, &mut second_budget).unwrap();

    assert!(first.shares_source_with(&second));
    assert_eq!(first.as_document_bytes(), b" [0] ");
    assert_eq!(first.as_value_bytes(), b"[0]");
    assert_eq!(second.as_document_bytes(), br#"{"answer":42} "#);
    assert_eq!(second.as_value_bytes(), br#"{"answer":42}"#);
}
