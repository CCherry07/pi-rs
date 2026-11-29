use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use pi_core::json::{
    JsonBudget, JsonDocument, JsonErrorKind, JsonPolicy, JsonSemanticPolicy, semantic_eq,
    semantically_equal_with_max_depth,
};
use serde_json::{Number, Value};

static PARSE_POLICY: JsonPolicy = JsonPolicy::new(
    "test.semantic-parse",
    8 * 1024 * 1024,
    8 * 1024 * 1024,
    Duration::from_secs(30),
);

static SEMANTIC_POLICY: JsonPolicy = JsonPolicy::new(
    "test.semantic",
    16 * 1024 * 1024,
    16 * 1024 * 1024,
    Duration::from_secs(30),
);

static DEEP_SEMANTIC_POLICY: JsonPolicy = JsonPolicy::new(
    "test.semantic-deep",
    8 * 1024 * 1024,
    8 * 1024 * 1024,
    Duration::from_secs(30),
);

fn parse(bytes: impl Into<Vec<u8>>) -> JsonDocument {
    let mut budget = JsonBudget::start(&PARSE_POLICY, None).unwrap();
    JsonDocument::parse_owned(bytes.into(), &mut budget).unwrap()
}

fn legacy_equal(left: &[u8], right: &[u8]) -> bool {
    let left: Value = serde_json::from_slice(left).unwrap();
    let right: Value = serde_json::from_slice(right).unwrap();
    semantically_equal_with_max_depth(&left, &right, 64).unwrap()
}

fn raw_equal(left: &[u8], right: &[u8]) -> bool {
    let left = parse(left);
    let right = parse(right);
    let mut budget = JsonBudget::start(&SEMANTIC_POLICY, None).unwrap();
    semantic_eq(
        &left,
        &right,
        JsonSemanticPolicy::LegacySerdeValue,
        &mut budget,
    )
    .unwrap()
}

fn nested_arrays(depth: usize, scalar: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(depth * 2 + scalar.len());
    bytes.resize(depth, b'[');
    bytes.extend_from_slice(scalar);
    bytes.resize(depth * 2 + scalar.len(), b']');
    bytes
}

fn repeated_array(element: &str, count: usize) -> Vec<u8> {
    format!(
        "[{}]",
        std::iter::repeat_n(element, count)
            .collect::<Vec<_>>()
            .join(",")
    )
    .into_bytes()
}

fn array_with_first(first: &str, rest: &str, count: usize) -> Vec<u8> {
    assert!(count > 0);
    let mut elements = Vec::with_capacity(count);
    elements.push(first);
    elements.extend(std::iter::repeat_n(rest, count - 1));
    format!("[{}]", elements.join(",")).into_bytes()
}

fn limited_policy(name: &'static str, max_work_units: u64) -> &'static JsonPolicy {
    Box::leak(Box::new(
        JsonPolicy::new(
            name,
            16 * 1024 * 1024,
            16 * 1024 * 1024,
            Duration::from_secs(30),
        )
        .with_max_work_units(max_work_units),
    ))
}

#[test]
fn semantic_equality_ignores_object_order_but_not_array_order() {
    let fixtures: &[(&[u8], &[u8])] = &[
        (
            br#"{"outer":{"first":1,"second":{"left":2,"right":3}},"tail":4}"#,
            br#"{"tail":4,"outer":{"second":{"right":3,"left":2},"first":1}}"#,
        ),
        (br#"[1,2]"#, br#"[2,1]"#),
        (
            br#"{"escaped":"line\nvalue"}"#,
            br#"{"escaped":"line\u000avalue"}"#,
        ),
        (
            br#"{"kind":true,"value":null}"#,
            br#"{"value":null,"kind":true}"#,
        ),
    ];

    for (left, right) in fixtures {
        assert_eq!(
            raw_equal(left, right),
            legacy_equal(left, right),
            "raw semantic equality diverged from the compatibility helper for {} and {}",
            String::from_utf8_lossy(left),
            String::from_utf8_lossy(right),
        );
    }

    assert!(raw_equal(fixtures[0].0, fixtures[0].1));
    assert!(!raw_equal(br#"[1,2]"#, br#"[2,1]"#));
}

#[test]
fn semantic_equality_uses_last_duplicate_member() {
    assert!(raw_equal(
        br#"{"same":1,"same":2,"other":3}"#,
        br#"{"other":3,"same":2}"#,
    ));
    assert!(!raw_equal(br#"{"same":1,"same":2}"#, br#"{"same":1}"#,));
    assert!(raw_equal(br#"{"name":0,"\u006eame":4}"#, br#"{"name":4}"#,));
    assert!(!raw_equal(br#"{"name":4,"\u006eame":0}"#, br#"{"name":4}"#,));
}

#[test]
fn semantic_equality_matches_serde_number_classes() {
    let lexemes = [
        "0",
        "-0",
        "1",
        "-1",
        "9223372036854775807",
        "9223372036854775808",
        "18446744073709551615",
        "-9223372036854775808",
        "-9223372036854775809",
        "1.0",
        "-0.0",
        "1e0",
        "1e-0",
        "5e-324",
        "1.7976931348623157e308",
        "18446744073709551616",
        "9007199254740992.0",
        "9007199254740993.0",
    ];
    let numbers = lexemes
        .iter()
        .map(|lexeme| {
            serde_json::from_str::<Number>(lexeme).unwrap_or_else(|error| {
                panic!("fixture {lexeme} left serde Number domain: {error}")
            })
        })
        .collect::<Vec<_>>();
    let documents = lexemes
        .iter()
        .map(|lexeme| parse(lexeme.as_bytes()))
        .collect::<Vec<_>>();

    for (left_index, left) in numbers.iter().enumerate() {
        for (right_index, right) in numbers.iter().enumerate() {
            let mut budget = JsonBudget::start(&SEMANTIC_POLICY, None).unwrap();
            let actual = semantic_eq(
                &documents[left_index],
                &documents[right_index],
                JsonSemanticPolicy::LegacySerdeValue,
                &mut budget,
            )
            .unwrap();
            assert_eq!(
                actual,
                left == right,
                "serde Number class/equality diverged for {} and {}",
                lexemes[left_index],
                lexemes[right_index],
            );
        }
    }

    assert!(!raw_equal(b"1", b"1.0"));
    assert!(!raw_equal(b"0", b"-0"));
    assert!(raw_equal(b"-0", b"-0.0"));
    assert!(raw_equal(b"1.0", b"1e0"));
}

#[test]
fn semantic_equality_normalizes_huge_decimal_lexemes() {
    let huge_integer = format!("1{}", "0".repeat(400));
    let equivalent = "10e399";
    assert!(raw_equal(huge_integer.as_bytes(), equivalent.as_bytes()));

    let giant_exponent = format!("1{}", "0".repeat(400));
    let predecessor = "9".repeat(400);
    let left = format!("1e{giant_exponent}");
    let right = format!("10e{predecessor}");
    assert!(raw_equal(left.as_bytes(), right.as_bytes()));

    let padded_left = format!("-001.2300e{giant_exponent}");
    assert!(
        JsonDocument::parse_owned(
            padded_left.into_bytes(),
            &mut JsonBudget::start(&PARSE_POLICY, None).unwrap(),
        )
        .is_err(),
        "JSON still rejects integer leading zeroes"
    );

    let left = format!("-1.2300e{giant_exponent}");
    let adjusted_exponent = format!("{}98", "9".repeat(398));
    let right = format!("-123e{adjusted_exponent}");
    assert!(raw_equal(left.as_bytes(), right.as_bytes()));

    let different_exponent = format!("-1.2300e{predecessor}");
    assert!(!raw_equal(left.as_bytes(), different_exponent.as_bytes()));
    let positive = left.trim_start_matches('-');
    assert!(!raw_equal(left.as_bytes(), positive.as_bytes()));
}

#[test]
fn semantic_equality_uses_pairwise_fallback_when_exactly_one_number_is_outside() {
    let accepted = "-0e9999999999999999999999999999999999999999";
    let outside = format!("1e{}", "9".repeat(400));
    assert!(serde_json::from_str::<Number>(accepted).is_ok());
    assert!(serde_json::from_str::<Number>(&outside).is_err());
    assert!(!raw_equal(accepted.as_bytes(), outside.as_bytes()));
}

#[test]
fn semantic_equality_fallback_crosses_signed_exponent_zero() {
    let left = format!("1{}e-1", "0".repeat(400));
    let right = "1e399";
    assert!(serde_json::from_str::<Number>(&left).is_err());
    assert!(serde_json::from_str::<Number>(right).is_err());
    assert!(raw_equal(left.as_bytes(), right.as_bytes()));
}

#[test]
fn semantic_equality_charges_duplicate_index_and_numeric_work() {
    let duplicate_left = parse(br#"{"k":1,"k":2}"#);
    let duplicate_right = parse(br#"{"k":2}"#);
    let mut duplicate_budget = JsonBudget::start(&SEMANTIC_POLICY, None).unwrap();
    assert!(
        semantic_eq(
            &duplicate_left,
            &duplicate_right,
            JsonSemanticPolicy::LegacySerdeValue,
            &mut duplicate_budget,
        )
        .unwrap()
    );
    assert_eq!(
        duplicate_budget.input_used(),
        (duplicate_left.byte_len() + duplicate_right.byte_len()) as u64,
    );
    let duplicate_work = duplicate_budget.work_used();
    assert!(duplicate_work > 0);

    let duplicate_limit = limited_policy("test.semantic-duplicate-work", duplicate_work - 1);
    let mut budget = JsonBudget::start(duplicate_limit, None).unwrap();
    assert_eq!(
        semantic_eq(
            &duplicate_left,
            &duplicate_right,
            JsonSemanticPolicy::LegacySerdeValue,
            &mut budget,
        )
        .unwrap_err()
        .kind,
        JsonErrorKind::WorkLimitExceeded {
            policy: "test.semantic-duplicate-work",
            limit: duplicate_work - 1,
        }
    );

    let huge_integer = parse(format!("1{}", "0".repeat(400)).into_bytes());
    let huge_exponent = parse(b"10e399".to_vec());
    let mut numeric_budget = JsonBudget::start(&SEMANTIC_POLICY, None).unwrap();
    assert!(
        semantic_eq(
            &huge_integer,
            &huge_exponent,
            JsonSemanticPolicy::LegacySerdeValue,
            &mut numeric_budget,
        )
        .unwrap()
    );
    let numeric_work = numeric_budget.work_used();
    assert!(numeric_work > duplicate_work);

    let numeric_limit = limited_policy("test.semantic-number-work", numeric_work - 1);
    let mut budget = JsonBudget::start(numeric_limit, None).unwrap();
    assert_eq!(
        semantic_eq(
            &huge_integer,
            &huge_exponent,
            JsonSemanticPolicy::LegacySerdeValue,
            &mut budget,
        )
        .unwrap_err()
        .kind,
        JsonErrorKind::WorkLimitExceeded {
            policy: "test.semantic-number-work",
            limit: numeric_work - 1,
        }
    );
}

#[test]
fn semantic_equality_charges_pending_index_materialization_work() {
    let left = parse(repeated_array("null", 128));
    let right = parse(repeated_array("null", 129));
    let mut budget = JsonBudget::start(&SEMANTIC_POLICY, None).unwrap();

    assert!(
        !semantic_eq(
            &left,
            &right,
            JsonSemanticPolicy::LegacySerdeValue,
            &mut budget,
        )
        .unwrap()
    );

    let left_elements = 128_u64;
    let right_elements = 129_u64;
    let scan_work = (left.byte_len() + right.byte_len()) as u64;
    let cursor_event_work = (left_elements + 2) + (right_elements + 2);
    let pending_nodes = (left_elements + 1) + (right_elements + 1);
    let expected_work = scan_work + cursor_event_work + 2 * pending_nodes + 1;
    assert_eq!(
        budget.work_used(),
        expected_work,
        "each pending node must charge allocation and materialization work before comparison",
    );
}

#[test]
fn semantic_equality_checks_deadline_during_pending_index_materialization() {
    let element_count = 128_usize;
    let left = parse(repeated_array("null", element_count));
    let right = parse(repeated_array("null", element_count + 1));
    let now = Instant::now();
    let clock_calls = Arc::new(AtomicUsize::new(0));
    let observed_calls = Arc::clone(&clock_calls);
    // start + admission + scanner start/finish + one check per cursor event, then allow the
    // materialization allocation checkpoint and expire at the materialization-loop checkpoint.
    let allowed_clock_calls = element_count + 7;
    let mut budget = JsonBudget::start_with_clock(&SEMANTIC_POLICY, None, move || {
        if observed_calls.fetch_add(1, Ordering::SeqCst) < allowed_clock_calls {
            now
        } else {
            now + Duration::from_secs(31)
        }
    })
    .unwrap();

    let error = semantic_eq(
        &left,
        &right,
        JsonSemanticPolicy::LegacySerdeValue,
        &mut budget,
    )
    .unwrap_err();
    assert_eq!(
        error.kind,
        JsonErrorKind::DeadlineExceeded {
            policy: "test.semantic",
        }
    );

    let left_elements = element_count as u64;
    let expected_work =
        left.byte_len() as u64 + (left_elements + 2) + (left_elements + 1) + (left_elements + 1);
    assert_eq!(
        budget.work_used(),
        expected_work,
        "deadline must fire after actual pending-node materialization, before the right scan",
    );
}

#[test]
fn semantic_equality_charges_bulk_array_pair_stack_work() {
    let element_count = 128_usize;
    let left = parse(array_with_first("false", "null", element_count));
    let right = parse(array_with_first("true", "null", element_count));
    let mut budget = JsonBudget::start(&SEMANTIC_POLICY, None).unwrap();

    assert!(
        !semantic_eq(
            &left,
            &right,
            JsonSemanticPolicy::LegacySerdeValue,
            &mut budget,
        )
        .unwrap()
    );

    let elements = element_count as u64;
    let scan_work = (left.byte_len() + right.byte_len()) as u64;
    let cursor_event_work = 2 * (elements + 2);
    let pending_materialization_work = 4 * (elements + 1);
    let pair_stack_work = 2 * elements;
    let expected_work =
        scan_work + cursor_event_work + pending_materialization_work + 1 + pair_stack_work + 1;
    assert_eq!(
        budget.work_used(),
        expected_work,
        "array pair-stack allocation and every pushed transition must be charged",
    );
}

#[test]
fn semantic_equality_checks_deadline_during_bulk_array_pair_stack() {
    let element_count = 5_000_usize;
    let left = parse(array_with_first("false", "null", element_count));
    let right = parse(array_with_first("true", "null", element_count));
    let scan_checkpoints = |bytes: usize| bytes / (4 * 1024);
    let materialization_checkpoints = (element_count + 1) / (4 * 1024);
    let per_document_calls =
        |bytes: usize| element_count + 6 + scan_checkpoints(bytes) + materialization_checkpoints;
    let calls_before_pair_allocation =
        3 + per_document_calls(left.byte_len()) + per_document_calls(right.byte_len());
    let allowed_clock_calls = calls_before_pair_allocation + 1;
    let now = Instant::now();
    let clock_calls = Arc::new(AtomicUsize::new(0));
    let observed_calls = Arc::clone(&clock_calls);
    let mut budget = JsonBudget::start_with_clock(&SEMANTIC_POLICY, None, move || {
        if observed_calls.fetch_add(1, Ordering::SeqCst) < allowed_clock_calls {
            now
        } else {
            now + Duration::from_secs(31)
        }
    })
    .unwrap();

    let error = semantic_eq(
        &left,
        &right,
        JsonSemanticPolicy::LegacySerdeValue,
        &mut budget,
    )
    .unwrap_err();
    assert_eq!(
        error.kind,
        JsonErrorKind::DeadlineExceeded {
            policy: "test.semantic",
        }
    );

    let elements = element_count as u64;
    let expected_work = (left.byte_len() + right.byte_len()) as u64
        + 2 * (elements + 2)
        + 4 * (elements + 1)
        + 1
        + elements
        + 4 * 1024;
    assert_eq!(
        budget.work_used(),
        expected_work,
        "deadline must interrupt actual pair pushes at the 4 KiB cadence",
    );
}

#[test]
fn semantic_equality_never_uses_native_recursion() {
    let left = parse(nested_arrays(100_000, b"1e0"));
    let right = parse(nested_arrays(100_000, b"1.0"));

    std::thread::Builder::new()
        .name("deep-json-semantic-equality".to_string())
        .stack_size(64 * 1024)
        .spawn(move || {
            let mut budget = JsonBudget::start(&DEEP_SEMANTIC_POLICY, None).unwrap();
            assert!(
                semantic_eq(
                    &left,
                    &right,
                    JsonSemanticPolicy::LegacySerdeValue,
                    &mut budget,
                )
                .unwrap()
            );
        })
        .unwrap()
        .join()
        .unwrap();
}
