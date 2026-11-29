use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use pi_core::json::{JsonBudget, JsonDocument, JsonErrorKind, JsonPolicy, JsonWriter};

static WRITER_POLICY: JsonPolicy = JsonPolicy::new(
    "test.writer",
    4 * 1024 * 1024,
    4 * 1024 * 1024,
    Duration::from_secs(30),
);

static TINY_OUTPUT_POLICY: JsonPolicy =
    JsonPolicy::new("test.writer-output", 1024, 4, Duration::from_secs(5));

static WRITER_DEADLINE_POLICY: JsonPolicy = JsonPolicy::new(
    "test.writer-deadline",
    32 * 1024,
    32 * 1024,
    Duration::from_secs(10),
);

static ENCODE_WORK_POLICY: JsonPolicy = JsonPolicy::new(
    "test.writer-encode-work",
    1024,
    1024,
    Duration::from_secs(5),
)
.with_max_work_units(12);

fn parse(bytes: Vec<u8>) -> JsonDocument {
    let mut budget = JsonBudget::start(&WRITER_POLICY, None).unwrap();
    JsonDocument::parse_owned(bytes, &mut budget).unwrap()
}

#[test]
fn raw_copy_preserves_whitespace_duplicates_escapes_and_number_lexemes() {
    let source = parse(
        br#" { "dup\u006cicate" : "line\nvalue" , "dup\u006cicate":1.2300e+04, "deep" : [[[[0]]]] } "#
            .to_vec(),
    );

    let mut raw_writer = JsonWriter::new(JsonBudget::start(&WRITER_POLICY, None).unwrap());
    raw_writer.raw_value(source.root()).unwrap();
    let raw = raw_writer.finish().unwrap();
    assert_eq!(raw.as_value_bytes(), source.as_value_bytes());

    let mut traversal_budget = JsonBudget::start(&WRITER_POLICY, None).unwrap();
    let mut object = source.object(&mut traversal_budget).unwrap();
    let mut member_writer = JsonWriter::new(JsonBudget::start(&WRITER_POLICY, None).unwrap());
    member_writer.begin_object().unwrap();
    while let Some(member) = object.next_member().unwrap() {
        member_writer.raw_member(member).unwrap();
    }
    member_writer.end_object().unwrap();
    let copied_members = member_writer.finish().unwrap();

    assert!(
        copied_members
            .as_value_bytes()
            .windows(br#""dup\u006cicate" : "line\nvalue""#.len())
            .any(|window| window == br#""dup\u006cicate" : "line\nvalue""#)
    );
    assert!(
        copied_members
            .as_value_bytes()
            .windows(b"1.2300e+04".len())
            .any(|window| window == b"1.2300e+04")
    );
    assert_eq!(
        copied_members
            .as_value_bytes()
            .windows(br#""dup\u006cicate""#.len())
            .filter(|window| *window == br#""dup\u006cicate""#)
            .count(),
        2
    );
}

#[test]
fn writer_builds_typed_nested_values_and_rejects_invalid_grammar() {
    let mut writer = JsonWriter::new(JsonBudget::start(&WRITER_POLICY, None).unwrap());
    writer.begin_object().unwrap();
    writer.member_name("null").unwrap();
    writer.null().unwrap();
    writer.member_name("bool").unwrap();
    writer.bool(true).unwrap();
    writer.member_name("array").unwrap();
    writer.begin_array().unwrap();
    writer.string("line\nvalue").unwrap();
    writer.number_lexeme("-0.50e+02").unwrap();
    writer.end_array().unwrap();
    writer.end_object().unwrap();
    assert_eq!(
        writer.finish().unwrap().as_value_bytes(),
        br#"{"null":null,"bool":true,"array":["line\nvalue",-0.50e+02]}"#
    );

    let mut invalid = JsonWriter::new(JsonBudget::start(&WRITER_POLICY, None).unwrap());
    invalid.begin_object().unwrap();
    let state_error = invalid.null().unwrap_err();
    assert_eq!(state_error.kind, JsonErrorKind::InvalidWriterState);
    assert_eq!(invalid.finish().unwrap_err(), state_error);

    let mut invalid_number = JsonWriter::new(JsonBudget::start(&WRITER_POLICY, None).unwrap());
    assert_eq!(
        invalid_number.number_lexeme("01").unwrap_err().kind,
        JsonErrorKind::Syntax(pi_core::json::JsonSyntaxCode::InvalidNumber)
    );
}

#[test]
fn serde_value_projection_and_jsonl_completion_match_current_bytes_and_order() {
    let value = serde_json::json!({
        "model": "fixture",
        "messages": [{"role": "user", "content": "line\nvalue"}],
        "stream": true,
        "temperature": 0.25
    });
    let mut expected = serde_json::to_vec(&value).unwrap();
    expected.push(b'\n');

    let mut writer = JsonWriter::new(JsonBudget::start(&WRITER_POLICY, None).unwrap());
    writer.serde_value(&value).unwrap();
    assert_eq!(writer.finish_line().unwrap(), expected);
}

#[test]
fn writer_charges_actual_encoding_work_before_retaining_output() {
    let mut writer = JsonWriter::new(JsonBudget::start(&ENCODE_WORK_POLICY, None).unwrap());
    let error = writer.string("abcd").unwrap_err();
    assert_eq!(
        error.kind,
        JsonErrorKind::WorkLimitExceeded {
            policy: "test.writer-encode-work",
            limit: 12,
        }
    );
    assert_eq!(writer.finish().unwrap_err(), error);
}

#[test]
fn writer_finish_checks_deadline_immediately_before_publication() {
    let now = Instant::now();
    let expired = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&expired);
    let budget = JsonBudget::start_with_clock(&WRITER_DEADLINE_POLICY, None, move || {
        if observed.load(Ordering::SeqCst) {
            now + Duration::from_secs(11)
        } else {
            now
        }
    })
    .unwrap();
    let mut writer = JsonWriter::new(budget);
    writer.null().unwrap();

    expired.store(true, Ordering::SeqCst);
    assert_eq!(
        writer.finish().unwrap_err().kind,
        JsonErrorKind::DeadlineExceeded {
            policy: "test.writer-deadline",
        }
    );
}

#[test]
fn writer_checks_deadlines_during_large_output_operations() {
    let source = parse({
        let mut bytes = Vec::with_capacity(16 * 1024 + 2);
        bytes.push(b'"');
        bytes.resize(16 * 1024 + 1, b'x');
        bytes.push(b'"');
        bytes
    });
    let now = Instant::now();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let budget = JsonBudget::start_with_clock(&WRITER_DEADLINE_POLICY, None, move || {
        if observed.fetch_add(1, Ordering::SeqCst) < 2 {
            now
        } else {
            now + Duration::from_secs(11)
        }
    })
    .unwrap();
    let mut writer = JsonWriter::new(budget);
    let error = writer.raw_value(source.root()).unwrap_err();
    assert_eq!(
        error.kind,
        JsonErrorKind::DeadlineExceeded {
            policy: "test.writer-deadline",
        }
    );
    assert_eq!(writer.finish().unwrap_err(), error);
}

#[test]
fn writer_never_publishes_partial_output() {
    let mut writer = JsonWriter::new(JsonBudget::start(&TINY_OUTPUT_POLICY, None).unwrap());
    writer.begin_array().unwrap();
    let error = writer.string("too large").unwrap_err();
    assert_eq!(
        error.kind,
        JsonErrorKind::OutputLimitExceeded {
            policy: "test.writer-output",
            limit: 4,
        }
    );

    let poisoned = writer.null().unwrap_err();
    assert_eq!(poisoned, error);
    let finish_error = writer.finish().unwrap_err();
    assert_eq!(finish_error, error);

    let mut incomplete = JsonWriter::new(JsonBudget::start(&WRITER_POLICY, None).unwrap());
    incomplete.begin_object().unwrap();
    assert_eq!(
        incomplete.finish().unwrap_err().kind,
        JsonErrorKind::InvalidWriterState
    );
}
