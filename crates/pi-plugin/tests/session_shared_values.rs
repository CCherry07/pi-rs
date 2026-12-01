use std::collections::BTreeMap;
use std::sync::Arc;

use pi_core::json::parse_raw_value;
use pi_core::session::{CustomEntry, SessionEntry, SessionRecord, SharedSessionRecord};
use pi_plugin::{
    SessionBoundaryDraft, SessionBoundaryDraftView, SessionEntryKind, SessionEntryView,
    SessionSnapshot, SessionTreeWireNode,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

const DEEP_VALUE_DEPTH: usize = 512;
const LEGACY_PLUGIN_MAX_DEPTH: usize = 1024;

fn nested_value(depth: usize) -> Arc<RawValue> {
    let mut bytes = Vec::with_capacity(depth * 2 + 6);
    bytes.extend(std::iter::repeat_n(b'[', depth));
    bytes.extend_from_slice(br#""leaf""#);
    bytes.extend(std::iter::repeat_n(b']', depth));
    parse_raw_value(&bytes).expect("nested fixture must be valid JSON")
}

fn future_boundary(payload: &RawValue) -> Arc<RawValue> {
    parse_raw_value(
        format!(
            r#"{{"type":"future_boundary","payload":{}}}"#,
            payload.get()
        )
        .as_bytes(),
    )
    .expect("future boundary must be valid JSON")
}

fn custom_record(raw_data: Arc<RawValue>) -> SharedSessionRecord {
    Arc::new(SessionRecord {
        id: "entry-1".to_string(),
        seq: 1,
        parent_id: None,
        timestamp_ms: 42,
        entry: Arc::new(SessionEntry::Custom(CustomEntry {
            custom_type: "fixture".to_string(),
            data: Some(raw_data),
        })),
        raw: None,
    })
}

fn serialize_raw(value: &impl Serialize) -> Arc<RawValue> {
    parse_raw_value(&serde_json::to_vec(value).expect("fixture must serialize")).unwrap()
}

fn deserialize_raw<T: for<'de> Deserialize<'de>>(raw: &RawValue) -> T {
    let mut deserializer = serde_json::Deserializer::from_str(raw.get());
    deserializer.disable_recursion_limit();
    let value = T::deserialize(&mut deserializer).expect("fixture must deserialize");
    deserializer.end().expect("fixture must consume its root");
    value
}

fn assert_nested_leaf(value: &RawValue, depth: usize) {
    assert_eq!(
        value.get(),
        format!("{}\"leaf\"{}", "[".repeat(depth), "]".repeat(depth))
    );
}

#[test]
fn boundary_draft_clones_share_known_and_invalid_payloads() {
    let known = SessionBoundaryDraft::custom(CustomEntry {
        custom_type: "fixture".to_string(),
        data: Some(parse_raw_value(br#"{"nested":[1,2,3]}"#).unwrap()),
    });
    let known_clone = known.clone();
    match (known.view(), known_clone.view()) {
        (SessionBoundaryDraftView::Custom(left), SessionBoundaryDraftView::Custom(right)) => {
            assert!(std::ptr::eq(left, right));
        }
        pair => panic!("unexpected known draft views: {pair:?}"),
    }

    let raw =
        parse_raw_value(br#"{"type":"future_boundary","payload":{"nested":[1,2,3]}}"#).unwrap();
    let invalid = SessionBoundaryDraft::invalid(Arc::clone(&raw));
    let invalid_clone = invalid.clone();
    match (invalid.view(), invalid_clone.view()) {
        (SessionBoundaryDraftView::Invalid(left), SessionBoundaryDraftView::Invalid(right)) => {
            assert!(Arc::ptr_eq(left, right));
            assert!(Arc::ptr_eq(left, &raw));
        }
        pair => panic!("unexpected invalid draft views: {pair:?}"),
    }
}

#[test]
fn boundary_draft_known_and_invalid_wire_is_unchanged_at_depth_limit() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let known = SessionBoundaryDraft::custom(CustomEntry {
                custom_type: "deep".to_string(),
                data: Some(nested_value(DEEP_VALUE_DEPTH)),
            });
            let known_wire = serialize_raw(&known);
            let known_round_trip: SessionBoundaryDraft = deserialize_raw(&known_wire);
            assert_eq!(serialize_raw(&known_round_trip).get(), known_wire.get());
            let SessionBoundaryDraftView::Custom(entry) = known_round_trip.view() else {
                panic!("known custom draft must remain typed");
            };
            assert_nested_leaf(entry.data.as_ref().expect("custom data"), DEEP_VALUE_DEPTH);

            let invalid =
                SessionBoundaryDraft::invalid(future_boundary(&nested_value(DEEP_VALUE_DEPTH)));
            let invalid_wire = serialize_raw(&invalid);
            let invalid_round_trip: SessionBoundaryDraft = deserialize_raw(&invalid_wire);
            assert_eq!(serialize_raw(&invalid_round_trip).get(), invalid_wire.get());
            let SessionBoundaryDraftView::Invalid(value) = invalid_round_trip.view() else {
                panic!("unknown proposal must remain invalid raw wire");
            };
            assert!(value.get().contains(nested_value(DEEP_VALUE_DEPTH).get()));
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn entry_views_and_tree_nodes_clone_without_copying_raw_values() {
    let record = custom_record(nested_value(DEEP_VALUE_DEPTH));
    let raw = serialize_raw(record.as_ref());
    let view = SessionEntryView::from_shared_record(
        Arc::clone(&record),
        SessionEntryKind::Custom,
        Arc::clone(&raw),
    )
    .expect("validated shared entry view");
    let view_clone = view.clone();

    assert!(Arc::ptr_eq(
        view.shared_record().expect("canonical record"),
        view_clone.shared_record().expect("cloned canonical record"),
    ));
    let first_raw = view.clone().into_shared_raw();
    let second_raw = view_clone.clone().into_shared_raw();
    assert!(Arc::ptr_eq(&first_raw, &second_raw));
    assert!(Arc::ptr_eq(&first_raw, &raw));

    let tree = SessionTreeWireNode::new(Arc::clone(&record), Vec::new(), None);
    let tree_clone = tree.clone();
    assert!(Arc::ptr_eq(tree.entry(), tree_clone.entry()));
    assert!(Arc::ptr_eq(tree.entry(), &record));

    let header = parse_raw_value(br#"{"type":"session","id":"session-1"}"#).unwrap();
    let snapshot = SessionSnapshot::new(
        "session-1".to_string(),
        "/workspace".into(),
        "/sessions".into(),
        None,
        None,
        Some(record.id.clone()),
        vec![view.clone()],
        vec![view],
        BTreeMap::new(),
        Arc::clone(&header),
    );
    let snapshot_clone = snapshot.clone();
    assert!(Arc::ptr_eq(
        snapshot.shared_raw_header(),
        snapshot_clone.shared_raw_header()
    ));
    assert!(Arc::ptr_eq(snapshot.shared_raw_header(), &header));
}

#[test]
fn entry_views_retain_validated_values_beyond_the_legacy_depth_limit() {
    let accepted = nested_value(LEGACY_PLUGIN_MAX_DEPTH + 1);
    let unique = SessionEntryView::new(
        "entry-unique".to_string(),
        None,
        42,
        SessionEntryKind::Custom,
        Arc::clone(&accepted),
    )
    .expect("validated raw value must be retained");
    assert!(Arc::ptr_eq(unique.raw(), &accepted));
    assert_nested_leaf(unique.raw(), LEGACY_PLUGIN_MAX_DEPTH + 1);

    let record = custom_record(parse_raw_value(br#"{"accepted":true}"#).unwrap());
    let shared = SessionEntryView::from_shared_record(
        record,
        SessionEntryKind::Custom,
        Arc::clone(&accepted),
    )
    .expect("validated shared raw value must be retained");
    let shared_clone = shared.clone();
    assert!(Arc::ptr_eq(shared.raw(), shared_clone.raw()));
    assert!(Arc::ptr_eq(&shared.into_raw(), &accepted));
}
