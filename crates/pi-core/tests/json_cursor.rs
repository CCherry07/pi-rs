use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use pi_core::json::{
    JsonAddress, JsonAddressSegment, JsonBudget, JsonCursorEvent, JsonDocument, JsonEditor,
    JsonErrorKind, JsonKind, JsonPolicy, MemberOccurrence,
};

static CURSOR_POLICY: JsonPolicy = JsonPolicy::new(
    "test.cursor",
    4 * 1024 * 1024,
    4 * 1024 * 1024,
    Duration::from_secs(30),
);

static TINY_WORK_POLICY: JsonPolicy =
    JsonPolicy::new("test.cursor-work", 1024, 1024, Duration::from_secs(5)).with_max_work_units(3);

static ZERO_EDIT_WORK_POLICY: JsonPolicy =
    JsonPolicy::new("test.edit-work", 1024, 1024, Duration::from_secs(5)).with_max_work_units(0);

static DEADLINE_POLICY: JsonPolicy =
    JsonPolicy::new("test.cursor-deadline", 1024, 1024, Duration::from_secs(10));

static TINY_DECODE_OUTPUT_POLICY: JsonPolicy =
    JsonPolicy::new("test.decode-output", 1024, 4, Duration::from_secs(5));

static DECODE_WORK_POLICY: JsonPolicy =
    JsonPolicy::new("test.decode-work", 1024, 1024, Duration::from_secs(5)).with_max_work_units(8);

fn parse(bytes: Vec<u8>) -> JsonDocument {
    let mut budget = JsonBudget::start(&CURSOR_POLICY, None).unwrap();
    JsonDocument::parse_owned(bytes, &mut budget).unwrap()
}

fn nested_arrays(depth: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(depth * 2 + 1);
    bytes.resize(depth, b'[');
    bytes.push(b'0');
    bytes.resize(depth * 2 + 1, b']');
    bytes
}

#[test]
fn validation_preserves_document_and_value_ranges() {
    let source = b" \r\n {\"escaped\\u006eame\" : -0.50e+02} \t".to_vec();
    let document = parse(source.clone());

    assert_eq!(document.as_document_bytes(), source);
    assert_eq!(
        document.as_value_bytes(),
        br#"{"escaped\u006eame" : -0.50e+02}"#
    );

    let root = document.root();
    assert_eq!(root.kind(), JsonKind::Object);
    assert_eq!(root.as_bytes(), document.as_value_bytes());
    assert!(root.share().shares_source_with(&document));

    let mut cursor_budget = JsonBudget::start(&CURSOR_POLICY, None).unwrap();
    let mut cursor = document.cursor(&mut cursor_budget).unwrap();
    assert!(matches!(
        cursor.next_event().unwrap(),
        Some(JsonCursorEvent::StartObject)
    ));

    let name = match cursor.next_event().unwrap() {
        Some(JsonCursorEvent::ObjectName(name)) => name,
        other => panic!("expected object name, got {other:?}"),
    };
    assert_eq!(name.raw_bytes(), br#""escaped\u006eame""#);
    let mut decode_budget = JsonBudget::start(&CURSOR_POLICY, None).unwrap();
    assert_eq!(
        name.copy_decoded(&mut decode_budget).unwrap(),
        "escapedname"
    );
    assert!(name.eq_decoded("escapedname", &mut decode_budget).unwrap());

    let number = match cursor.next_event().unwrap() {
        Some(JsonCursorEvent::Scalar(fragment)) => fragment,
        other => panic!("expected scalar, got {other:?}"),
    };
    assert_eq!(number.kind(), JsonKind::Number);
    assert_eq!(number.number_lexeme().unwrap(), "-0.50e+02");
    assert!(matches!(
        cursor.next_event().unwrap(),
        Some(JsonCursorEvent::EndObject)
    ));
    assert!(cursor.next_event().unwrap().is_none());
}

#[test]
fn scalar_access_and_array_iteration_are_explicit_and_checked() {
    let document =
        parse(br#"[true,"line\nvalue",18446744073709551615,-9223372036854775808]"#.to_vec());
    let mut budget = JsonBudget::start(&CURSOR_POLICY, None).unwrap();
    let mut array = document.array(&mut budget).unwrap();

    assert!(array.next_element().unwrap().unwrap().as_bool().unwrap());
    let string = array.next_element().unwrap().unwrap();
    let mut decode_budget = JsonBudget::start(&CURSOR_POLICY, None).unwrap();
    assert_eq!(string.as_str(&mut decode_budget).unwrap(), "line\nvalue");
    assert_eq!(
        array.next_element().unwrap().unwrap().as_u64().unwrap(),
        u64::MAX
    );
    assert_eq!(
        array.next_element().unwrap().unwrap().as_i64().unwrap(),
        i64::MIN
    );
    assert!(array.next_element().unwrap().is_none());

    let mut wrong_kind_budget = JsonBudget::start(&CURSOR_POLICY, None).unwrap();
    let error = match document.object(&mut wrong_kind_budget) {
        Ok(_) => panic!("array unexpectedly exposed an object cursor"),
        Err(error) => error,
    };
    assert_eq!(
        error.kind,
        JsonErrorKind::TypeMismatch {
            expected: JsonKind::Object,
            actual: JsonKind::Array,
        }
    );
}

#[test]
fn escaped_string_decode_admits_output_and_checks_during_the_actual_loop() {
    let document = parse(br#""\u0061\u0062\u0063\u0064\u0065""#.to_vec());
    let mut output_budget = JsonBudget::start(&TINY_DECODE_OUTPUT_POLICY, None).unwrap();
    assert_eq!(
        document.root().as_str(&mut output_budget).unwrap_err().kind,
        JsonErrorKind::OutputLimitExceeded {
            policy: "test.decode-output",
            limit: 4,
        }
    );

    let now = Instant::now();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let mut deadline_budget = JsonBudget::start_with_clock(&DEADLINE_POLICY, None, move || {
        if observed.fetch_add(1, Ordering::SeqCst) < 3 {
            now
        } else {
            now + Duration::from_secs(11)
        }
    })
    .unwrap();
    let deadline_document = parse(br#""\u0061""#.to_vec());
    assert_eq!(
        deadline_document
            .root()
            .as_str(&mut deadline_budget)
            .unwrap_err()
            .kind,
        JsonErrorKind::DeadlineExceeded {
            policy: "test.cursor-deadline",
        }
    );
}

#[test]
fn escaped_string_decode_charges_actual_work_before_publication() {
    let document = parse(br#""\u0061""#.to_vec());
    let mut budget = JsonBudget::start(&DECODE_WORK_POLICY, None).unwrap();
    assert_eq!(
        document.root().as_str(&mut budget).unwrap_err().kind,
        JsonErrorKind::WorkLimitExceeded {
            policy: "test.decode-work",
            limit: 8,
        }
    );
}

#[test]
fn cursor_skips_one_hundred_thousand_nested_values_on_small_stack() {
    let document = parse(nested_arrays(100_000));

    std::thread::Builder::new()
        .name("deep-json-cursor-skip".to_string())
        .stack_size(64 * 1024)
        .spawn(move || {
            let mut budget = JsonBudget::start(&CURSOR_POLICY, None).unwrap();
            let mut cursor = document.cursor(&mut budget).unwrap();
            cursor.skip_value().unwrap();
            assert!(cursor.next_event().unwrap().is_none());
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn validation_traversal_and_edit_work_exhaustion_are_deterministic() {
    let expected = JsonErrorKind::WorkLimitExceeded {
        policy: "test.cursor-work",
        limit: 3,
    };

    let mut validation_budget = JsonBudget::start(&TINY_WORK_POLICY, None).unwrap();
    let validation_error =
        JsonDocument::parse_owned(b"null".to_vec(), &mut validation_budget).unwrap_err();
    assert_eq!(validation_error.kind, expected);
    assert_eq!(validation_budget.work_used(), 3);

    let document = parse(br#"{"target":1}"#.to_vec());
    for _ in 0..2 {
        let mut traversal_budget = JsonBudget::start(&TINY_WORK_POLICY, None).unwrap();
        let traversal_error = match document.cursor(&mut traversal_budget) {
            Ok(_) => panic!("traversal unexpectedly succeeded"),
            Err(error) => error,
        };
        assert_eq!(traversal_error.kind, expected);
        assert_eq!(traversal_budget.work_used(), 3);
    }

    let replacement = parse(b"2".to_vec());
    let budget = JsonBudget::start(&ZERO_EDIT_WORK_POLICY, None).unwrap();
    let mut root_editor = JsonEditor::new(&document, budget);
    let root_error = root_editor
        .replace(&JsonAddress::root(), replacement.root())
        .unwrap_err();
    assert_eq!(
        root_error.kind,
        JsonErrorKind::WorkLimitExceeded {
            policy: "test.edit-work",
            limit: 0,
        }
    );

    for _ in 0..2 {
        let budget = JsonBudget::start(&TINY_WORK_POLICY, None).unwrap();
        let mut editor = JsonEditor::new(&document, budget);
        let error = editor
            .replace(
                &JsonAddress::from(vec![JsonAddressSegment::ObjectMember {
                    name: "target".to_string(),
                    occurrence: MemberOccurrence::First,
                }]),
                replacement.root(),
            )
            .unwrap_err();
        assert_eq!(error.kind, expected);
    }
}

#[test]
fn validation_traversal_and_edit_deadlines_use_the_injected_clock() {
    fn expired_after_start(policy: &'static JsonPolicy) -> JsonBudget {
        let now = Instant::now();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        JsonBudget::start_with_clock(policy, None, move || {
            if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                now
            } else {
                now + Duration::from_secs(11)
            }
        })
        .unwrap()
    }

    let expected = JsonErrorKind::DeadlineExceeded {
        policy: "test.cursor-deadline",
    };

    let mut validation_budget = expired_after_start(&DEADLINE_POLICY);
    let validation_error =
        JsonDocument::parse_owned(b"null".to_vec(), &mut validation_budget).unwrap_err();
    assert_eq!(validation_error.kind, expected);

    let document = parse(br#"{"target":1}"#.to_vec());
    let mut traversal_budget = expired_after_start(&DEADLINE_POLICY);
    let traversal_error = match document.cursor(&mut traversal_budget) {
        Ok(_) => panic!("traversal unexpectedly succeeded"),
        Err(error) => error,
    };
    assert_eq!(traversal_error.kind, expected);

    let replacement = parse(b"2".to_vec());
    let budget = expired_after_start(&DEADLINE_POLICY);
    let mut editor = JsonEditor::new(&document, budget);
    let edit_error = editor
        .replace(
            &JsonAddress::from(vec![JsonAddressSegment::ObjectMember {
                name: "target".to_string(),
                occurrence: MemberOccurrence::First,
            }]),
            replacement.root(),
        )
        .unwrap_err();
    assert_eq!(edit_error.kind, expected);
}
