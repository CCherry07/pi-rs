use std::time::Duration;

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
