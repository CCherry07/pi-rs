use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use pi_core::json::{JsonErrorKind, JsonPolicy};
use serde_json::Value;

use super::{
    LineFraming, SessionCodecErrorKind, SessionCodecPolicies, SessionLineCodec, append_batch_jsonl,
    append_batch_jsonl_with_clock, encode_noop_stream, encode_noop_stream_with_clock,
    write_main_branch_jsonl, write_main_branch_jsonl_with_clock,
    write_main_branch_jsonl_with_fault,
};
use crate::history::{SessionHeader, SessionMutation, SessionStore};

fn leak_policy(name: &'static str, bytes: u64) -> &'static JsonPolicy {
    Box::leak(Box::new(JsonPolicy::new(
        name,
        bytes,
        bytes,
        Duration::from_secs(30),
    )))
}

fn policies(header: u64, record: u64, stream: u64) -> SessionCodecPolicies {
    SessionCodecPolicies {
        header: leak_policy("test-session-header", header),
        record: leak_policy("test-session-record", record),
        stream: leak_policy("test-session-stream", stream),
    }
}

fn leak_custom_policy(
    name: &'static str,
    input: u64,
    output: u64,
    work: u64,
    elapsed: Duration,
) -> &'static JsonPolicy {
    Box::leak(Box::new(
        JsonPolicy::new(name, input, output, elapsed).with_max_work_units(work),
    ))
}

fn custom_policies(
    header: &'static JsonPolicy,
    record: &'static JsonPolicy,
    stream: &'static JsonPolicy,
) -> SessionCodecPolicies {
    SessionCodecPolicies {
        header,
        record,
        stream,
    }
}

fn canonical_header() -> Vec<u8> {
    br#"{"kind":"header","version":4,"id":"session","createdAt":1,"cwd":"/project"}"#.to_vec()
}

fn message_record(seq: u64, id: &str) -> Vec<u8> {
    message_record_with_timestamp(seq, id, "1")
}

fn message_record_with_timestamp(seq: u64, id: &str, timestamp: &str) -> Vec<u8> {
    format!(
        r#"{{"kind":"entry","lane":"main","type":"message","id":"{id}","seq":{seq},"parentId":null,"timestamp":{timestamp},"message":{{"role":"user","content":"hello","timestamp":1}}}}"#
    )
    .into_bytes()
}

fn production_accepts(header: &[u8], records: &[&[u8]]) -> bool {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("oracle.jsonl");
    let bytes = stream(
        header,
        &records
            .iter()
            .map(|record| (*record, LineFraming::Lf))
            .collect::<Vec<_>>(),
    );
    std::fs::write(&path, bytes).unwrap();
    SessionStore::read(path).is_ok()
}

fn stream(header: &[u8], records: &[(&[u8], LineFraming)]) -> Vec<u8> {
    let mut bytes = header.to_vec();
    bytes.push(b'\n');
    for (record, framing) in records {
        bytes.extend_from_slice(record);
        match framing {
            LineFraming::Lf => bytes.push(b'\n'),
            LineFraming::CrLf => bytes.extend_from_slice(b"\r\n"),
            LineFraming::Unterminated => {}
        }
    }
    bytes
}

#[test]
fn private_session_codecs_preserve_byte_golden_fixtures() {
    let codec = SessionLineCodec::new(SessionCodecPolicies::default());
    let header = br#" { "kind" : "header", "version":4, "id":"s\u0065ssion", "createdAt":1, "cwd":"/project", "parentSessionId":"parent", "metadata":{"owner":"agent"}, "future":{"n":1e+009}, "dupe":1, "dupe":2 } "#;
    let records = [
        br#"{"kind":"entry","lane":"main","type":"message","id":"message","seq":1,"parentId":null,"timestamp":1,"message":{"role":"user","content":[{"type":"text","text":"hello","future":{"nested":[1,2,3]}}],"timestamp":1,"futureMessage":true},"futureRecord":"keep"}"#.to_vec(),
        br#"{"kind":"entry","lane":"main","type":"custom_message","id":"custom-message","seq":2,"parentId":"message","timestamp":2,"customType":"notice","content":"plugin context","display":true,"details":{"source":"plugin"}}"#.to_vec(),
        br#"{"kind":"entry","lane":"main","type":"context_edit","id":"edit","seq":3,"parentId":"custom-message","timestamp":3,"targetId":"message","replacement":{"content":[{"type":"text","text":"replacement"}]}}"#.to_vec(),
        br#"{"kind":"entry","lane":"main","type":"compaction","id":"compaction","seq":4,"parentId":"edit","timestamp":4,"summary":"summary","retainedTail":[{"role":"custom-role","content":{"future":[[[0]]]},"timestamp":4}],"tokensBefore":99,"details":{"unknown":true}}"#.to_vec(),
        br#"{"kind":"record","type":"operation_started","id":"run","seq":5,"lane":"main","timestamp":5,"sourceLeafId":null,"intent":{"kind":"run","originalPrompt":[],"initialMessages":[],"future":{"deep":[1]}}}"#.to_vec(),
        br#"{"kind":"lane","seq":6,"lane":"worker","leafId":"message","futureLane":true}"#.to_vec(),
        br#"{"kind":"fact","seq":7,"fact":"name","name":"title","futureFact":true}"#.to_vec(),
        br#"{"kind":"entry","lane":"main","type":"custom","id":"extension","seq":8,"parentId":"compaction","timestamp":8,"customType":"future.extension","data":{"unknown":true,"unknown":false,"huge":1e+999999}}"#.to_vec(),
    ];
    let input = stream(
        header,
        &records
            .iter()
            .enumerate()
            .map(|(index, record)| {
                (
                    record.as_slice(),
                    if index == records.len() - 1 {
                        LineFraming::Unterminated
                    } else if index == 1 {
                        LineFraming::CrLf
                    } else {
                        LineFraming::Lf
                    },
                )
            })
            .collect::<Vec<_>>(),
    );

    let decoded = codec.decode_stream(Cursor::new(&input)).unwrap();
    let mut encoded = Vec::new();
    encode_noop_stream(&mut encoded, &decoded).unwrap();
    assert_eq!(encoded, input);

    let expected_header: SessionHeader = serde_json::from_slice(header).unwrap();
    assert_eq!(
        decoded.header.head.as_header().unwrap().version,
        expected_header.version as u64
    );
    assert_eq!(
        decoded.header.head.as_header().unwrap().id,
        expected_header.id
    );
    assert_eq!(
        decoded.header.head.as_header().unwrap().created_at,
        expected_header.created_at
    );
    assert_eq!(
        decoded.header.head.as_header().unwrap().cwd,
        expected_header.cwd
    );
    assert_eq!(
        decoded.header.head.as_header().unwrap().parent_session_id,
        expected_header.parent_session_id
    );
    assert_eq!(
        decoded.header.head.as_header().unwrap().metadata.is_some(),
        expected_header.metadata.is_some()
    );

    for (raw, view) in records.iter().zip(&decoded.records).take(records.len() - 1) {
        let expected: SessionMutation = serde_json::from_slice(raw).unwrap();
        let head = view.head.as_mutation().unwrap();
        assert_eq!(head.seq, expected.seq());
        assert_eq!(head.kind.as_str(), raw_mutation_kind(&expected));
        match expected {
            SessionMutation::Entry { lane, record } => {
                assert_eq!(head.lane, lane);
                assert_eq!(head.id.as_deref(), Some(record.id.as_str()));
                assert_eq!(head.parent_id.as_deref(), record.parent_id.as_deref());
                assert_eq!(head.timestamp_ms, Some(record.timestamp_ms));
                assert_eq!(
                    head.entry_type.as_deref(),
                    serde_json::to_value(record.entry.entry_type())
                        .unwrap()
                        .as_str()
                );
            }
            SessionMutation::Record { record } => {
                assert_eq!(head.lane.as_deref(), Some(record.lane.as_str()));
                assert_eq!(head.id.as_deref(), Some(record.id.as_str()));
                assert_eq!(head.timestamp_ms, Some(record.timestamp_ms));
                assert_eq!(
                    head.entry_type.as_deref(),
                    serde_json::to_value(record.record.record_type())
                        .unwrap()
                        .as_str()
                );
            }
            SessionMutation::Lane {
                ref lane,
                ref leaf_id,
                ..
            } => {
                assert_eq!(head.lane.as_deref(), Some(lane.as_str()));
                assert_eq!(head.leaf_id.as_deref(), leaf_id.as_deref());
            }
            SessionMutation::Fact { .. } => {}
        }
    }
}

fn raw_mutation_kind(mutation: &SessionMutation) -> &'static str {
    match mutation {
        SessionMutation::Entry { .. } => "entry",
        SessionMutation::Record { .. } => "record",
        SessionMutation::Lane { .. } => "lane",
        SessionMutation::Fact { .. } => "fact",
    }
}

#[test]
fn numeric_heads_match_production_safe_integer_boundaries() {
    const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
    let codec = SessionLineCodec::new(SessionCodecPolicies::default());

    for (created_at, accepted) in [
        ("0", true),
        ("9007199254740991", true),
        ("-1", false),
        ("9007199254740992", false),
    ] {
        let header = format!(
            r#"{{"kind":"header","version":4,"id":"session","createdAt":{created_at},"cwd":"/project"}}"#
        );
        assert_eq!(production_accepts(header.as_bytes(), &[]), accepted);
        assert_eq!(
            codec.decode_header_slice(header.as_bytes()).is_ok(),
            accepted
        );
    }

    for (seq, accepted) in [
        (1, true),
        (MAX_SAFE_INTEGER, true),
        (0, false),
        (MAX_SAFE_INTEGER + 1, false),
    ] {
        let mutation = format!(r#"{{"kind":"lane","seq":{seq},"lane":"main","leafId":null}}"#);
        assert!(serde_json::from_slice::<SessionMutation>(mutation.as_bytes()).is_ok());
        if seq == 1 || !accepted {
            assert_eq!(
                production_accepts(&canonical_header(), &[mutation.as_bytes()]),
                accepted
            );
        }
        assert_eq!(
            codec.decode_record_slice(mutation.as_bytes()).is_ok(),
            accepted
        );
    }

    for (timestamp, accepted) in [
        ("0", true),
        ("9007199254740991", true),
        ("-1", false),
        ("9007199254740992", false),
        (r#""1970-01-01T00:00:00Z""#, true),
        (r#""1969-12-31T23:59:59.999Z""#, false),
    ] {
        let mutation = message_record_with_timestamp(1, "timestamp", timestamp);
        assert!(serde_json::from_slice::<SessionMutation>(&mutation).is_ok());
        assert_eq!(
            production_accepts(&canonical_header(), &[&mutation]),
            accepted
        );
        assert_eq!(codec.decode_record_slice(&mutation).is_ok(), accepted);
    }
}

#[test]
fn mutation_heads_ignore_fields_owned_by_other_variants() {
    let codec = SessionLineCodec::new(SessionCodecPolicies::default());
    let variants = [
        br#"{"kind":"lane","seq":1,"lane":"worker","leafId":null,"type":null,"type":false,"id":1,"id":2,"parentId":true,"timestamp":{}}"#.as_slice(),
        br#"{"kind":"fact","seq":1,"fact":"name","name":"title","id":null,"id":false,"lane":1,"lane":2,"type":null,"leafId":{}}"#.as_slice(),
        br#"{"kind":"entry","seq":1,"lane":"main","type":"context_edit","id":"edit","parentId":null,"timestamp":1,"targetId":"target","replacement":{"content":[]},"leafId":null,"leafId":false,"fact":null,"fact":[]}"#.as_slice(),
    ];

    for variant in variants {
        assert!(serde_json::from_slice::<SessionMutation>(variant).is_ok());
        let decoded = codec.decode_record_slice(variant).unwrap();
        assert!(decoded.head.as_mutation().is_some());
    }
}

#[test]
fn typed_head_rejections_match_the_current_serde_contract() {
    let codec = SessionLineCodec::new(SessionCodecPolicies::default());
    let invalid_header = br#"{"kind":"header","version":4,"id":"session","createdAt":1,"cwd":"/project","parentSessionId":null}"#;
    assert!(serde_json::from_slice::<SessionHeader>(invalid_header).is_err());
    assert!(codec.decode_header_slice(invalid_header).is_err());

    for invalid in [
        br#"{"kind":"entry","type":"future","id":"entry","seq":1,"parentId":null,"timestamp":1}"#.as_slice(),
        br#"{"kind":"entry","type":"custom","id":"entry","seq":1,"parentId":1,"timestamp":1,"customType":"x"}"#.as_slice(),
        br#"{"kind":"lane","seq":1,"lane":"worker","leafId":true}"#.as_slice(),
        br#"{"kind":"fact","seq":1,"fact":"future"}"#.as_slice(),
    ] {
        assert!(serde_json::from_slice::<SessionMutation>(invalid).is_err());
        let error = codec.decode_record_slice(invalid).unwrap_err();
        assert!(!error.is_repairable_torn_tail());
    }
}

#[test]
fn raw_session_codec_accepts_and_drops_a_100_000_depth_leaf_on_a_small_stack() {
    let handle = std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let mut record = br#"{"kind":"entry","lane":"main","type":"custom","id":"deep","seq":1,"parentId":null,"timestamp":1,"customType":"deep","data":"#.to_vec();
            record.extend(std::iter::repeat_n(b'[', 100_000));
            record.push(b'0');
            record.extend(std::iter::repeat_n(b']', 100_000));
            record.push(b'}');
            let input = stream(&canonical_header(), &[(&record, LineFraming::Lf)]);
            let codec = SessionLineCodec::new(SessionCodecPolicies::default());
            let decoded = codec.decode_stream(Cursor::new(&input)).unwrap();
            let mut encoded = Vec::new();
            encode_noop_stream(&mut encoded, &decoded).unwrap();
            assert_eq!(encoded, input);
            drop(decoded);
        })
        .unwrap();
    handle.join().unwrap();
}

#[test]
fn header_limit_is_checked_before_parse_or_file_creation() {
    let codec = SessionLineCodec::new(policies(64, 1024, 4096));
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("session.jsonl");
    let mut header = canonical_header();
    header.extend_from_slice(&[b' '; 65]);

    let error = write_main_branch_jsonl(&codec, &path, &header, &[]).unwrap_err();

    assert!(matches!(
        error.kind,
        SessionCodecErrorKind::Json(JsonErrorKind::InputLimitExceeded { .. })
    ));
    assert!(!path.exists());
}

#[test]
fn record_limit_is_checked_before_replay_or_tail_repair() {
    let codec = SessionLineCodec::new(policies(256, 64, 4096));
    let oversized_torn = [b"{\"kind\":\"entry\"".as_slice(), &[b' '; 65]].concat();
    let input = stream(
        &canonical_header(),
        &[(&oversized_torn, LineFraming::Unterminated)],
    );

    let error = codec.decode_stream(Cursor::new(input)).unwrap_err();

    assert!(matches!(
        error.kind,
        SessionCodecErrorKind::Json(JsonErrorKind::InputLimitExceeded { .. })
    ));
    assert!(!error.is_repairable_torn_tail());
}

#[test]
fn stream_limit_rejects_without_partial_state() {
    let first = message_record(1, "first");
    let second = message_record(2, "second");
    let complete = stream(
        &canonical_header(),
        &[(&first, LineFraming::Lf), (&second, LineFraming::Lf)],
    );
    let limit = (canonical_header().len() + 1 + first.len() + 1) as u64;
    let codec = SessionLineCodec::new(policies(256, 1024, limit));
    let mut destination = vec![
        codec
            .decode_record_line(message_record(9, "sentinel"))
            .unwrap(),
    ];
    let before = destination[0].document.as_document_bytes().to_vec();

    let error = codec
        .decode_stream_into(Cursor::new(complete), &mut destination)
        .unwrap_err();

    assert!(matches!(
        error.kind,
        SessionCodecErrorKind::StreamLimit { .. }
    ));
    assert_eq!(destination.len(), 1);
    assert_eq!(destination[0].document.as_document_bytes(), before);
}

#[test]
fn append_batch_checks_every_record_and_the_complete_stream_before_write() {
    let first = message_record(1, "first");
    let oversized = [message_record(2, "second"), vec![b' '; 128]].concat();
    let codec = SessionLineCodec::new(policies(256, 160, 4096));
    let mut writer = Vec::new();

    let record_error = append_batch_jsonl(
        &codec,
        &mut writer,
        &[first.as_slice(), oversized.as_slice()],
    )
    .unwrap_err();
    assert!(matches!(
        record_error.kind,
        SessionCodecErrorKind::Json(JsonErrorKind::InputLimitExceeded { .. })
    ));
    assert!(writer.is_empty());

    let third = message_record(3, "third");
    let aggregate_limit = (first.len() + 1 + third.len()) as u64;
    let codec = SessionLineCodec::new(policies(256, 1024, aggregate_limit));
    let stream_error =
        append_batch_jsonl(&codec, &mut writer, &[first.as_slice(), third.as_slice()]).unwrap_err();
    assert!(matches!(
        stream_error.kind,
        SessionCodecErrorKind::Json(JsonErrorKind::OutputLimitExceeded {
            policy: "test-session-stream",
            limit,
        }) if limit == aggregate_limit
    ));
    assert!(writer.is_empty());
}

#[test]
fn append_batch_accounts_for_exact_document_bytes_before_write() {
    let canonical = message_record(1, "spaced");
    let spaced = [vec![b' '; 128], canonical.clone(), vec![b' '; 128]].concat();
    let value_only_limit = u64::try_from(canonical.len() + 1).unwrap();
    let codec = SessionLineCodec::new(policies(256, 1024, value_only_limit));
    let mut writer = Vec::new();

    let error = append_batch_jsonl(&codec, &mut writer, &[&spaced]).unwrap_err();

    assert!(matches!(
        error.kind,
        SessionCodecErrorKind::Json(JsonErrorKind::OutputLimitExceeded {
            policy: "test-session-stream",
            limit,
        }) if limit == value_only_limit
    ));
    assert!(writer.is_empty());
}

#[test]
fn encoder_budgets_enforce_output_work_and_deadline_before_writer_mutation() {
    let record = message_record(1, "budgeted");
    let roomy_header = leak_custom_policy(
        "encode-header-roomy",
        4096,
        4096,
        1_000_000,
        Duration::from_secs(30),
    );
    let small_record_output = leak_custom_policy(
        "encode-record-output",
        4096,
        32,
        1_000_000,
        Duration::from_secs(30),
    );
    let roomy_stream = leak_custom_policy(
        "encode-stream-roomy",
        4096,
        4096,
        1_000_000,
        Duration::from_secs(30),
    );
    let codec = SessionLineCodec::new(custom_policies(
        roomy_header,
        small_record_output,
        roomy_stream,
    ));
    let mut writer = Vec::new();
    let record_output = append_batch_jsonl(&codec, &mut writer, &[&record]).unwrap_err();
    assert!(matches!(
        record_output.kind,
        SessionCodecErrorKind::Json(JsonErrorKind::OutputLimitExceeded {
            policy: "encode-record-output",
            limit: 32,
        })
    ));
    assert!(writer.is_empty());

    let roomy_record = leak_custom_policy(
        "encode-record-roomy",
        4096,
        4096,
        1_000_000,
        Duration::from_secs(30),
    );
    let stream_output = u64::try_from(record.len()).unwrap();
    let small_stream_output = leak_custom_policy(
        "encode-stream-output",
        4096,
        stream_output,
        1_000_000,
        Duration::from_secs(30),
    );
    let codec = SessionLineCodec::new(custom_policies(
        roomy_header,
        roomy_record,
        small_stream_output,
    ));
    let stream_output_error = append_batch_jsonl(&codec, &mut writer, &[&record]).unwrap_err();
    assert!(matches!(
        stream_output_error.kind,
        SessionCodecErrorKind::Json(JsonErrorKind::OutputLimitExceeded {
            policy: "encode-stream-output",
            limit,
        }) if limit == stream_output
    ));
    assert!(writer.is_empty());

    let many_records = (1..=32)
        .map(|seq| message_record(seq, &format!("many-{seq}")))
        .collect::<Vec<_>>();
    let many_refs = many_records.iter().map(Vec::as_slice).collect::<Vec<_>>();
    let work_limit = u64::try_from(many_records[0].len() + 1).unwrap() * 4;
    let low_work_stream = leak_custom_policy(
        "encode-stream-work",
        64 * 1024,
        64 * 1024,
        work_limit,
        Duration::from_secs(30),
    );
    let codec = SessionLineCodec::new(custom_policies(roomy_header, roomy_record, low_work_stream));
    let work_error = append_batch_jsonl(&codec, &mut writer, &many_refs).unwrap_err();
    assert!(matches!(
        work_error.kind,
        SessionCodecErrorKind::Json(JsonErrorKind::WorkLimitExceeded {
            policy: "encode-stream-work",
            limit,
        }) if limit == work_limit
    ));
    assert!(writer.is_empty());

    let deadline_stream = leak_custom_policy(
        "encode-stream-deadline",
        4096,
        4096,
        1_000_000,
        Duration::from_secs(1),
    );
    let codec = SessionLineCodec::new(custom_policies(roomy_header, roomy_record, deadline_stream));
    let start = Instant::now();
    let calls = Arc::new(AtomicUsize::new(0));
    let deadline_error = append_batch_jsonl_with_clock(&codec, &mut writer, &[&record], {
        let calls = Arc::clone(&calls);
        move || {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                start
            } else {
                start + Duration::from_secs(2)
            }
        }
    })
    .unwrap_err();
    assert!(matches!(
        deadline_error.kind,
        SessionCodecErrorKind::Json(JsonErrorKind::DeadlineExceeded {
            policy: "encode-stream-deadline",
        })
    ));
    assert!(writer.is_empty());
}

#[test]
fn noop_and_file_encoders_enforce_stream_budgets_before_publication() {
    let record = message_record(1, "all-encoders");
    let input = stream(&canonical_header(), &[(&record, LineFraming::Lf)]);
    let roomy_header = leak_custom_policy(
        "all-encoders-header",
        4096,
        4096,
        1_000_000,
        Duration::from_secs(30),
    );
    let roomy_record = leak_custom_policy(
        "all-encoders-record",
        4096,
        4096,
        1_000_000,
        Duration::from_secs(30),
    );
    let low_output_stream = leak_custom_policy(
        "noop-stream-output",
        4096,
        u64::try_from(input.len() - 1).unwrap(),
        1_000_000,
        Duration::from_secs(30),
    );
    let codec = SessionLineCodec::new(custom_policies(
        roomy_header,
        roomy_record,
        low_output_stream,
    ));
    let decoded = codec.decode_stream(Cursor::new(&input)).unwrap();
    let mut writer = Vec::new();
    let error = encode_noop_stream(&mut writer, &decoded).unwrap_err();
    assert!(matches!(
        error.kind,
        SessionCodecErrorKind::Json(JsonErrorKind::OutputLimitExceeded {
            policy: "noop-stream-output",
            limit,
        }) if limit == u64::try_from(input.len() - 1).unwrap()
    ));
    assert!(writer.is_empty());

    let small_header_output = leak_custom_policy(
        "noop-header-output",
        4096,
        64,
        1_000_000,
        Duration::from_secs(30),
    );
    let roomy_stream = leak_custom_policy(
        "noop-stream-roomy",
        4096,
        4096,
        1_000_000,
        Duration::from_secs(30),
    );
    let codec = SessionLineCodec::new(custom_policies(
        small_header_output,
        roomy_record,
        roomy_stream,
    ));
    let decoded = codec.decode_stream(Cursor::new(&input)).unwrap();
    let header_error = encode_noop_stream(&mut writer, &decoded).unwrap_err();
    assert!(matches!(
        header_error.kind,
        SessionCodecErrorKind::Json(JsonErrorKind::OutputLimitExceeded {
            policy: "noop-header-output",
            limit: 64,
        })
    ));
    assert!(writer.is_empty());

    let low_work_stream =
        leak_custom_policy("file-stream-work", 4096, 4096, 1, Duration::from_secs(30));
    let codec = SessionLineCodec::new(custom_policies(roomy_header, roomy_record, low_work_stream));
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("work-limited.jsonl");
    let error = write_main_branch_jsonl(
        &codec,
        &path,
        canonical_header(),
        std::slice::from_ref(&record),
    )
    .unwrap_err();
    assert!(matches!(
        error.kind,
        SessionCodecErrorKind::Json(JsonErrorKind::WorkLimitExceeded {
            policy: "file-stream-work",
            limit: 1,
        })
    ));
    assert!(!path.exists());
}

#[test]
fn every_encoder_checks_an_injected_stream_deadline_before_mutation() {
    let record = message_record(1, "deadline");
    let deadline_stream = leak_custom_policy(
        "all-encoders-deadline",
        4096,
        4096,
        1_000_000,
        Duration::from_secs(1),
    );
    let roomy_header = leak_custom_policy(
        "deadline-header",
        4096,
        4096,
        1_000_000,
        Duration::from_secs(30),
    );
    let roomy_record = leak_custom_policy(
        "deadline-record",
        4096,
        4096,
        1_000_000,
        Duration::from_secs(30),
    );
    let codec = SessionLineCodec::new(custom_policies(roomy_header, roomy_record, deadline_stream));
    let input = stream(&canonical_header(), &[(&record, LineFraming::Lf)]);
    let decoded = codec.decode_stream(Cursor::new(&input)).unwrap();
    let start = Instant::now();
    let expired_clock = || {
        let calls = Arc::new(AtomicUsize::new(0));
        move || {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                start
            } else {
                start + Duration::from_secs(2)
            }
        }
    };

    let mut writer = Vec::new();
    let noop_error =
        encode_noop_stream_with_clock(&mut writer, &decoded, expired_clock()).unwrap_err();
    assert!(matches!(
        noop_error.kind,
        SessionCodecErrorKind::Json(JsonErrorKind::DeadlineExceeded {
            policy: "all-encoders-deadline",
        })
    ));
    assert!(writer.is_empty());

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("deadline.jsonl");
    let file_error = write_main_branch_jsonl_with_clock(
        &codec,
        &path,
        canonical_header(),
        &[record],
        expired_clock(),
    )
    .unwrap_err();
    assert!(matches!(
        file_error.kind,
        SessionCodecErrorKind::Json(JsonErrorKind::DeadlineExceeded {
            policy: "all-encoders-deadline",
        })
    ));
    assert!(!path.exists());
}

#[test]
fn main_branch_writer_stages_and_cleans_up_after_injected_write_failure() {
    let codec = SessionLineCodec::new(SessionCodecPolicies::default());
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("session.jsonl");
    let old = b"old session bytes\n";
    std::fs::write(&target, old).unwrap();
    let record = message_record(1, "fault");

    let error = write_main_branch_jsonl_with_fault(
        &codec,
        &target,
        canonical_header(),
        std::slice::from_ref(&record),
        16,
    )
    .unwrap_err();

    assert!(matches!(error.kind, SessionCodecErrorKind::Io(_)));
    assert_eq!(std::fs::read(&target).unwrap(), old);
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);

    std::fs::remove_file(&target).unwrap();
    let error =
        write_main_branch_jsonl_with_fault(&codec, &target, canonical_header(), &[record], 16)
            .unwrap_err();
    assert!(matches!(error.kind, SessionCodecErrorKind::Io(_)));
    assert!(!target.exists());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
}

#[test]
fn torn_tail_categories_match_legacy_serde_classification() {
    let valid = message_record(1, "valid");
    let syntax = br#"{"kind":]}"#;
    let eof = br#"{"kind":"entry""#;
    let invalid_utf8 = b"{\"kind\":\"\xff\"}";
    for malformed in [syntax.as_slice(), eof.as_slice(), invalid_utf8.as_slice()] {
        let legacy = serde_json::from_slice::<Value>(malformed).unwrap_err();
        assert!(legacy.is_syntax() || legacy.is_eof());
    }

    let codec = SessionLineCodec::new(SessionCodecPolicies::default());
    for (malformed, framing) in [
        (syntax.as_slice(), LineFraming::Lf),
        (eof.as_slice(), LineFraming::Unterminated),
        (invalid_utf8.as_slice(), LineFraming::Unterminated),
    ] {
        let error = codec
            .decode_stream(Cursor::new(stream(
                &canonical_header(),
                &[(malformed, framing)],
            )))
            .unwrap_err();
        assert!(error.is_repairable_torn_tail(), "{error:?}");
    }

    let non_final = codec
        .decode_stream(Cursor::new(stream(
            &canonical_header(),
            &[(eof, LineFraming::Lf), (&valid, LineFraming::Lf)],
        )))
        .unwrap_err();
    assert!(!non_final.is_repairable_torn_tail());

    let malformed_header = codec
        .decode_stream(Cursor::new([syntax.as_slice(), b"\n"].concat()))
        .unwrap_err();
    assert!(!malformed_header.is_repairable_torn_tail());

    let shape = br#"{"kind":"future","seq":2}"#;
    let shape_error = codec
        .decode_stream(Cursor::new(stream(
            &canonical_header(),
            &[(shape, LineFraming::Lf)],
        )))
        .unwrap_err();
    assert!(matches!(shape_error.kind, SessionCodecErrorKind::Shape(_)));
    assert!(!shape_error.is_repairable_torn_tail());

    let semantic = br#"{"kind":"lane","seq":0,"lane":"main","leafId":null}"#;
    let semantic_error = codec
        .decode_stream(Cursor::new(stream(
            &canonical_header(),
            &[(semantic, LineFraming::Lf)],
        )))
        .unwrap_err();
    assert!(matches!(
        semantic_error.kind,
        SessionCodecErrorKind::Semantic(_)
    ));
    assert!(!semantic_error.is_repairable_torn_tail());

    let limited = SessionLineCodec::new(policies(256, 8, 4096));
    let resource_error = limited
        .decode_stream(Cursor::new(stream(
            &canonical_header(),
            &[(eof, LineFraming::Unterminated)],
        )))
        .unwrap_err();
    assert!(matches!(
        resource_error.kind,
        SessionCodecErrorKind::Json(JsonErrorKind::InputLimitExceeded { .. })
    ));
    assert!(!resource_error.is_repairable_torn_tail());
}

#[test]
fn direct_and_batch_record_errors_require_explicit_physical_finality() {
    let codec = SessionLineCodec::new(SessionCodecPolicies::default());
    let eof = br#"{"kind":"entry""#;
    let valid = message_record(1, "valid");

    let direct = codec.decode_record_slice(eof).unwrap_err();
    assert!(!direct.is_repairable_torn_tail());

    let mut writer = Vec::new();
    let first_of_many =
        append_batch_jsonl(&codec, &mut writer, &[eof.as_slice(), &valid]).unwrap_err();
    assert!(!first_of_many.is_repairable_torn_tail());
    assert!(writer.is_empty());

    let explicit_final =
        append_batch_jsonl(&codec, &mut writer, &[&valid, eof.as_slice()]).unwrap_err();
    assert!(explicit_final.is_repairable_torn_tail());
    assert!(writer.is_empty());
}

#[test]
fn no_op_and_main_branch_writers_freeze_framing_rules() {
    let record = message_record(1, "message");
    let mut input = canonical_header();
    input.extend_from_slice(b"\r\n");
    input.extend_from_slice(&record);
    let codec = SessionLineCodec::new(SessionCodecPolicies::default());
    let decoded = codec.decode_stream(Cursor::new(&input)).unwrap();

    let mut noop = Vec::new();
    encode_noop_stream(&mut noop, &decoded).unwrap();
    assert_eq!(
        noop, input,
        "no-op retains CRLF and unterminated final record"
    );

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("main-branch.jsonl");
    write_main_branch_jsonl(&codec, &path, canonical_header(), &[record]).unwrap();
    let written = std::fs::read(path).unwrap();
    assert!(written.ends_with(b"\n"));
    assert_eq!(written.iter().filter(|byte| **byte == b'\n').count(), 2);
    assert!(!written.contains(&b'\r'));
}
