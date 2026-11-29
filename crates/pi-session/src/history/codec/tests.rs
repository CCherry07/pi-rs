use std::io::Cursor;
use std::time::Duration;

use pi_core::json::{JsonErrorKind, JsonPolicy};
use serde_json::Value;

use super::{
    LineFraming, SessionCodecErrorKind, SessionCodecPolicies, SessionLineCodec, append_batch_jsonl,
    encode_noop_stream, write_main_branch_jsonl,
};
use crate::history::{SessionHeader, SessionMutation};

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

fn canonical_header() -> Vec<u8> {
    br#"{"kind":"header","version":4,"id":"session","createdAt":1,"cwd":"/project"}"#.to_vec()
}

fn message_record(seq: u64, id: &str) -> Vec<u8> {
    format!(
        r#"{{"kind":"entry","lane":"main","type":"message","id":"{id}","seq":{seq},"parentId":null,"timestamp":1,"message":{{"role":"user","content":"hello","timestamp":1}}}}"#
    )
    .into_bytes()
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
        SessionCodecErrorKind::StreamLimit { .. }
    ));
    assert!(writer.is_empty());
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
