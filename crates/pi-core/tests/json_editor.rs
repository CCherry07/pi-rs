use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use pi_core::json::{
    JsonAddress, JsonAddressSegment, JsonBudget, JsonBuffer, JsonDocument, JsonEditor,
    JsonErrorKind, JsonKind, JsonPolicy, MemberOccurrence,
};

static EDITOR_POLICY: JsonPolicy = JsonPolicy::new(
    "test.editor",
    4 * 1024 * 1024,
    4 * 1024 * 1024,
    Duration::from_secs(30),
);

static TINY_WORK_POLICY: JsonPolicy =
    JsonPolicy::new("test.editor-work", 1024, 1024, Duration::from_secs(5)).with_max_work_units(3);

static DEADLINE_POLICY: JsonPolicy =
    JsonPolicy::new("test.editor-deadline", 1024, 1024, Duration::from_secs(10));

static DETACH_DEADLINE_POLICY: JsonPolicy = JsonPolicy::new(
    "test.detach-deadline",
    32 * 1024,
    32 * 1024,
    Duration::from_secs(10),
);

static TINY_ENCODE_OUTPUT_POLICY: JsonPolicy =
    JsonPolicy::new("test.editor-encode-output", 1024, 4, Duration::from_secs(5));

static BOOKKEEPING_WORK_POLICY: JsonPolicy = JsonPolicy::new(
    "test.editor-bookkeeping",
    1024,
    1024 * 1024,
    Duration::from_secs(5),
)
.with_max_work_units(7_000);

fn parse(bytes: Vec<u8>) -> JsonDocument {
    let mut budget = JsonBudget::start(&EDITOR_POLICY, None).unwrap();
    JsonDocument::parse_owned(bytes, &mut budget).unwrap()
}

fn member(name: &str, occurrence: MemberOccurrence) -> JsonAddress {
    JsonAddress::from(vec![JsonAddressSegment::ObjectMember {
        name: name.to_string(),
        occurrence,
    }])
}

fn nested_arrays(depth: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(depth * 2 + 1);
    bytes.resize(depth, b'[');
    bytes.push(b'0');
    bytes.resize(depth * 2 + 1, b']');
    bytes
}

#[test]
fn editor_rewrites_one_shallow_member_and_raw_copies_deep_siblings() {
    let deep = nested_arrays(100_000);
    let mut source_bytes = br#" { "before" : "same\nbytes", "deep" : "#.to_vec();
    source_bytes.extend_from_slice(&deep);
    source_bytes.extend_from_slice(br#", "target" : 1.00e+00, "after" : {"x":true} } "#);
    let source = parse(source_bytes.clone());
    let replacement = parse(b"2".to_vec());

    let expected = {
        let needle = b"1.00e+00";
        let start = source_bytes
            .windows(needle.len())
            .position(|window| window == needle)
            .unwrap();
        let mut bytes = source_bytes;
        bytes.splice(start..start + needle.len(), b"2".iter().copied());
        bytes
    };

    std::thread::Builder::new()
        .name("deep-json-editor".to_string())
        .stack_size(64 * 1024)
        .spawn(move || {
            let budget = JsonBudget::start(&EDITOR_POLICY, None).unwrap();
            let mut editor = JsonEditor::new(&source, budget);
            editor
                .replace(
                    &member("target", MemberOccurrence::First),
                    replacement.root(),
                )
                .unwrap();
            let edited = editor.finish().unwrap();
            assert_eq!(edited.as_document_bytes(), expected);
            assert!(
                edited
                    .as_document_bytes()
                    .windows(deep.len())
                    .any(|window| window == deep)
            );
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn editor_addresses_duplicate_member_occurrences_explicitly() {
    let source = parse(br#"{"same":1,"same":2,"same":3}"#.to_vec());
    let replacement = parse(b"9".to_vec());

    let budget = JsonBudget::start(&EDITOR_POLICY, None).unwrap();
    let mut second = JsonEditor::new(&source, budget);
    second
        .replace(
            &member("same", MemberOccurrence::Nth(1)),
            replacement.root(),
        )
        .unwrap();
    assert_eq!(
        second.finish().unwrap().as_value_bytes(),
        br#"{"same":1,"same":9,"same":3}"#
    );

    let budget = JsonBudget::start(&EDITOR_POLICY, None).unwrap();
    let mut last = JsonEditor::new(&source, budget);
    last.replace(&member("same", MemberOccurrence::Last), replacement.root())
        .unwrap();
    assert_eq!(
        last.finish().unwrap().as_value_bytes(),
        br#"{"same":1,"same":2,"same":9}"#
    );
}

#[test]
fn editor_admits_encoded_member_names_before_retaining_them() {
    let source = parse(b"{}".to_vec());
    let value = parse(b"null".to_vec());
    let mut editor = JsonEditor::new(
        &source,
        JsonBudget::start(&TINY_ENCODE_OUTPUT_POLICY, None).unwrap(),
    );

    assert_eq!(
        editor
            .upsert_object_member(&JsonAddress::root(), "long", value.root())
            .unwrap_err()
            .kind,
        JsonErrorKind::OutputLimitExceeded {
            policy: "test.editor-encode-output",
            limit: 4,
        }
    );
}

#[test]
fn editor_removes_upserts_overlays_and_rejects_overlaps() {
    let source = parse(br#"{"array":[1,2,3],"same":1}"#.to_vec());
    let replacement = parse(b"9".to_vec());
    let mut editor = JsonEditor::new(&source, JsonBudget::start(&EDITOR_POLICY, None).unwrap());
    editor
        .remove(&JsonAddress::from(vec![
            JsonAddressSegment::ObjectMember {
                name: "array".to_string(),
                occurrence: MemberOccurrence::First,
            },
            JsonAddressSegment::ArrayIndex(1),
        ]))
        .unwrap();
    editor
        .upsert_object_member(&JsonAddress::root(), "same", replacement.root())
        .unwrap();
    let added = parse(b"true".to_vec());
    editor
        .upsert_object_member(&JsonAddress::root(), "added", added.root())
        .unwrap();
    assert_eq!(
        editor.finish().unwrap().as_value_bytes(),
        br#"{"array":[1,3],"same":9,"added":true}"#
    );

    let overlay = parse(br#"{"same":9,"added":true}"#.to_vec());
    let mut overlay_editor =
        JsonEditor::new(&source, JsonBudget::start(&EDITOR_POLICY, None).unwrap());
    overlay_editor
        .overlay_top_level_object(overlay.root())
        .unwrap();
    assert_eq!(
        overlay_editor.finish().unwrap().as_value_bytes(),
        br#"{"array":[1,2,3],"same":9,"added":true}"#
    );

    let mut overlapping =
        JsonEditor::new(&source, JsonBudget::start(&EDITOR_POLICY, None).unwrap());
    let same = member("same", MemberOccurrence::First);
    overlapping.replace(&same, replacement.root()).unwrap();
    assert_eq!(
        overlapping.replace(&same, added.root()).unwrap_err().kind,
        JsonErrorKind::InvalidEdit
    );
    assert_eq!(
        overlapping.remove(&JsonAddress::root()).unwrap_err().kind,
        JsonErrorKind::InvalidEdit
    );
}

#[test]
fn rejected_root_replacement_preserves_accepted_kind() {
    let source = parse(b"null".to_vec());
    let array = parse(b"[]".to_vec());
    let object = parse(b"{}".to_vec());
    let mut editor = JsonEditor::new(&source, JsonBudget::start(&EDITOR_POLICY, None).unwrap());

    editor.replace(&JsonAddress::root(), array.root()).unwrap();
    assert_eq!(
        editor
            .replace(&JsonAddress::root(), object.root())
            .unwrap_err()
            .kind,
        JsonErrorKind::InvalidEdit
    );

    let edited = editor.finish().unwrap();
    assert_eq!(edited.as_value_bytes(), b"[]");
    assert_eq!(edited.root_kind(), JsonKind::Array);
    let mut budget = JsonBudget::start(&EDITOR_POLICY, None).unwrap();
    assert!(edited.array(&mut budget).is_ok());
}

#[test]
fn many_zero_length_insertions_exhaust_bookkeeping_work_deterministically() {
    let source = parse(b"{}".to_vec());
    let value = parse(b"null".to_vec());
    let mut editor = JsonEditor::new(
        &source,
        JsonBudget::start(&BOOKKEEPING_WORK_POLICY, None).unwrap(),
    );

    let mut failure = None;
    for index in 0..128 {
        if let Err(error) = editor.upsert_object_member(
            &JsonAddress::root(),
            &format!("field_{index}"),
            value.root(),
        ) {
            failure = Some(error);
            break;
        }
    }
    let error = match failure {
        Some(error) => error,
        None => editor.finish().unwrap_err(),
    };
    assert_eq!(
        error.kind,
        JsonErrorKind::WorkLimitExceeded {
            policy: "test.editor-bookkeeping",
            limit: 7_000,
        }
    );
}

#[test]
fn failed_duplicate_overlay_cannot_publish_a_successful_prefix() {
    let source = parse(br#"{"base":0}"#.to_vec());
    let overlay = parse(br#"{"a":1,"a":2}"#.to_vec());
    let mut editor = JsonEditor::new(&source, JsonBudget::start(&EDITOR_POLICY, None).unwrap());

    let error = editor.overlay_top_level_object(overlay.root()).unwrap_err();
    assert_eq!(
        error.kind,
        JsonErrorKind::DuplicateField {
            name: "a".to_string(),
        }
    );
    assert_eq!(editor.finish().unwrap_err(), error);
}

#[test]
fn no_op_finish_checks_deadline_immediately_before_publication() {
    let source = parse(b"null".to_vec());
    let now = Instant::now();
    let expired = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&expired);
    let budget = JsonBudget::start_with_clock(&DEADLINE_POLICY, None, move || {
        if observed.load(Ordering::SeqCst) {
            now + Duration::from_secs(11)
        } else {
            now
        }
    })
    .unwrap();
    let editor = JsonEditor::new(&source, budget);

    expired.store(true, Ordering::SeqCst);
    assert_eq!(
        editor.finish().unwrap_err().kind,
        JsonErrorKind::DeadlineExceeded {
            policy: "test.editor-deadline",
        }
    );
}

#[test]
fn no_op_edit_shares_the_original_source_without_reparse() {
    let source = parse(br#" {"same":1,"same":2} "#.to_vec());
    let budget = JsonBudget::start(&EDITOR_POLICY, None).unwrap();
    let edited = JsonEditor::new(&source, budget).finish().unwrap();

    assert!(source.shares_source_with(&edited));
    assert_eq!(
        source.as_document_bytes().as_ptr(),
        edited.as_document_bytes().as_ptr()
    );
    assert_eq!(source.as_document_bytes(), edited.as_document_bytes());
}

#[test]
fn detachment_checks_deadlines_during_large_flat_copies() {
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
    let mut budget = JsonBudget::start_with_clock(&DETACH_DEADLINE_POLICY, None, move || {
        if observed.fetch_add(1, Ordering::SeqCst) < 2 {
            now
        } else {
            now + Duration::from_secs(11)
        }
    })
    .unwrap();
    let error = source.detached_copy(&mut budget).unwrap_err();
    assert_eq!(
        error.kind,
        JsonErrorKind::DeadlineExceeded {
            policy: "test.detach-deadline",
        }
    );
}

#[test]
fn policy_owned_detachment_releases_a_disproportionate_source() {
    let mut bytes = b"null".to_vec();
    bytes.resize(1024 * 1024, b'x');
    let selected_start = bytes.len();
    bytes.extend_from_slice(br#" {"selected":true} "#);
    let selected_end = bytes.len();
    let source = JsonBuffer::from_vec(bytes);

    let mut first_budget = JsonBudget::start(&EDITOR_POLICY, None).unwrap();
    let first = JsonDocument::parse_shared_range(source.clone(), 0..4, &mut first_budget).unwrap();
    let mut selected_budget = JsonBudget::start(&EDITOR_POLICY, None).unwrap();
    let selected = JsonDocument::parse_shared_range(
        source,
        selected_start..selected_end,
        &mut selected_budget,
    )
    .unwrap();
    assert!(first.shares_source_with(&selected));

    let mut detach_budget = JsonBudget::start(&EDITOR_POLICY, None).unwrap();
    let detached = selected.detached_copy(&mut detach_budget).unwrap();

    assert!(!first.shares_source_with(&detached));
    assert!(!selected.shares_source_with(&detached));
    assert_eq!(detached.as_document_bytes(), selected.as_document_bytes());
    assert_eq!(detached.as_value_bytes(), selected.as_value_bytes());
}

#[test]
fn edit_work_exhaustion_is_deterministic() {
    let source = parse(br#"{"target":1}"#.to_vec());
    let replacement = parse(b"2".to_vec());
    let expected = JsonErrorKind::WorkLimitExceeded {
        policy: "test.editor-work",
        limit: 3,
    };

    for _ in 0..2 {
        let budget = JsonBudget::start(&TINY_WORK_POLICY, None).unwrap();
        let mut editor = JsonEditor::new(&source, budget);
        let error = editor
            .replace(
                &member("target", MemberOccurrence::First),
                replacement.root(),
            )
            .unwrap_err();
        assert_eq!(error.kind, expected);
    }
}

#[test]
fn edit_deadline_uses_the_injected_clock() {
    let source = parse(br#"{"target":1}"#.to_vec());
    let replacement = parse(b"2".to_vec());
    let now = Instant::now();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let budget = JsonBudget::start_with_clock(&DEADLINE_POLICY, None, move || {
        if observed.fetch_add(1, Ordering::SeqCst) == 0 {
            now
        } else {
            now + Duration::from_secs(11)
        }
    })
    .unwrap();

    let mut editor = JsonEditor::new(&source, budget);
    let error = editor
        .replace(
            &member("target", MemberOccurrence::First),
            replacement.root(),
        )
        .unwrap_err();
    assert_eq!(
        error.kind,
        JsonErrorKind::DeadlineExceeded {
            policy: "test.editor-deadline",
        }
    );
}
