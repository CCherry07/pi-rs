use std::collections::BTreeMap;
use std::sync::Arc;

use pi_core::json::{from_slice_with_max_depth, to_vec_with_max_depth};
use pi_core::session::{CustomEntry, SessionEntry, SessionRecord, SharedSessionRecord};
use pi_plugin::{
    SessionBoundaryDraft, SessionBoundaryDraftView, SessionEntryKind, SessionEntryView,
    SessionSnapshot, SessionTreeWireNode,
};
use serde_json::{Value, json};

const DEEP_VALUE_DEPTH: usize = 512;
const PLUGIN_DOCUMENT_MAX_DEPTH: usize = 1024;

fn nested_value(depth: usize) -> Value {
    (0..depth).fold(json!("leaf"), |value, _| Value::Array(vec![value]))
}

fn custom_record(raw_data: Value) -> SharedSessionRecord {
    Arc::new(SessionRecord {
        id: "entry-1".to_string(),
        seq: 1,
        parent_id: None,
        timestamp_ms: 42,
        entry: Arc::new(SessionEntry::Custom(CustomEntry {
            custom_type: "fixture".to_string(),
            data: Some(raw_data),
        })),
    })
}

fn assert_nested_leaf(mut value: &Value, depth: usize) {
    for _ in 0..depth {
        value = value
            .as_array()
            .and_then(|values| values.first())
            .expect("one nested array level");
    }
    assert_eq!(value.as_str(), Some("leaf"));
}

#[test]
fn boundary_draft_clones_share_known_and_invalid_payloads() {
    let known = SessionBoundaryDraft::custom(CustomEntry {
        custom_type: "fixture".to_string(),
        data: Some(json!({"nested": [1, 2, 3]})),
    });
    let known_clone = known.clone();
    match (known.view(), known_clone.view()) {
        (SessionBoundaryDraftView::Custom(left), SessionBoundaryDraftView::Custom(right)) => {
            assert!(std::ptr::eq(left, right));
        }
        pair => panic!("unexpected known draft views: {pair:?}"),
    }

    let invalid = SessionBoundaryDraft::invalid(json!({
        "type": "future_boundary",
        "payload": {"nested": [1, 2, 3]},
    }));
    let invalid_clone = invalid.clone();
    match (invalid.view(), invalid_clone.view()) {
        (SessionBoundaryDraftView::Invalid(left), SessionBoundaryDraftView::Invalid(right)) => {
            assert!(std::ptr::eq(left, right));
        }
        pair => panic!("unexpected invalid draft views: {pair:?}"),
    }
}

#[test]
fn boundary_draft_known_and_invalid_wire_is_unchanged_at_depth_limit() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let shallow_known = SessionBoundaryDraft::custom(CustomEntry {
                custom_type: "fixture".to_string(),
                data: Some(json!({"answer": 42})),
            });
            assert_eq!(
                to_vec_with_max_depth(&shallow_known, PLUGIN_DOCUMENT_MAX_DEPTH).unwrap(),
                br#"{"type":"custom","customType":"fixture","data":{"answer":42}}"#
            );

            let shallow_invalid = SessionBoundaryDraft::invalid(json!({
                "type": "future_boundary",
                "payload": {"answer": 42},
            }));
            assert_eq!(
                to_vec_with_max_depth(&shallow_invalid, PLUGIN_DOCUMENT_MAX_DEPTH).unwrap(),
                br#"{"type":"future_boundary","payload":{"answer":42}}"#
            );

            let known = SessionBoundaryDraft::custom(CustomEntry {
                custom_type: "deep".to_string(),
                data: Some(nested_value(DEEP_VALUE_DEPTH)),
            });
            let known_wire =
                to_vec_with_max_depth(&known, PLUGIN_DOCUMENT_MAX_DEPTH).expect("known wire");
            let known_round_trip: SessionBoundaryDraft =
                from_slice_with_max_depth(&known_wire, PLUGIN_DOCUMENT_MAX_DEPTH)
                    .expect("known draft round trip");
            assert_eq!(
                to_vec_with_max_depth(&known_round_trip, PLUGIN_DOCUMENT_MAX_DEPTH).unwrap(),
                known_wire
            );
            let SessionBoundaryDraftView::Custom(entry) = known_round_trip.view() else {
                panic!("known custom draft must remain typed");
            };
            assert_nested_leaf(entry.data.as_ref().expect("custom data"), DEEP_VALUE_DEPTH);

            let invalid = SessionBoundaryDraft::invalid(json!({
                "type": "future_boundary",
                "payload": nested_value(DEEP_VALUE_DEPTH),
            }));
            let invalid_wire =
                to_vec_with_max_depth(&invalid, PLUGIN_DOCUMENT_MAX_DEPTH).expect("invalid wire");
            let invalid_round_trip: SessionBoundaryDraft =
                from_slice_with_max_depth(&invalid_wire, PLUGIN_DOCUMENT_MAX_DEPTH)
                    .expect("invalid draft round trip");
            assert_eq!(
                to_vec_with_max_depth(&invalid_round_trip, PLUGIN_DOCUMENT_MAX_DEPTH).unwrap(),
                invalid_wire
            );
            let SessionBoundaryDraftView::Invalid(value) = invalid_round_trip.view() else {
                panic!("unknown proposal must remain invalid raw wire");
            };
            assert_nested_leaf(&value["payload"], DEEP_VALUE_DEPTH);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn entry_views_and_tree_nodes_clone_without_copying_raw_values() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let record = custom_record(nested_value(DEEP_VALUE_DEPTH));
            let raw = Arc::new(
                pi_core::json::to_value_with_max_depth(record.as_ref(), PLUGIN_DOCUMENT_MAX_DEPTH)
                    .expect("record wire"),
            );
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

            let copied_wire = view_clone.into_raw();
            assert_eq!(
                to_vec_with_max_depth(&copied_wire, PLUGIN_DOCUMENT_MAX_DEPTH).unwrap(),
                to_vec_with_max_depth(raw.as_ref(), PLUGIN_DOCUMENT_MAX_DEPTH).unwrap(),
            );

            let tree = SessionTreeWireNode::new(Arc::clone(&record), Vec::new(), None);
            let tree_clone = tree.clone();
            assert!(Arc::ptr_eq(tree.entry(), tree_clone.entry()));
            assert!(Arc::ptr_eq(tree.entry(), &record));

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
                json!({"type": "session", "id": "session-1"}),
            );
            let snapshot_clone = snapshot.clone();
            assert!(Arc::ptr_eq(
                snapshot.shared_raw_header(),
                snapshot_clone.shared_raw_header(),
            ));
            assert!(Arc::ptr_eq(
                snapshot.entries()[0]
                    .shared_record()
                    .expect("snapshot canonical record"),
                snapshot_clone.entries()[0]
                    .shared_record()
                    .expect("cloned snapshot canonical record"),
            ));
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn entry_view_admission_rejects_over_limit_values_before_ownership_can_diverge() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let error = SessionEntryView::new(
                "entry-over-limit".to_string(),
                None,
                42,
                SessionEntryKind::Custom,
                nested_value(PLUGIN_DOCUMENT_MAX_DEPTH + 1),
            )
            .expect_err("owned raw values beyond the plugin bound must be rejected");
            assert!(error.to_string().contains("limit of 1024"));

            let record = custom_record(json!({"accepted": true}));
            let error = SessionEntryView::from_shared_record(
                Arc::clone(&record),
                SessionEntryKind::Custom,
                Arc::new(nested_value(PLUGIN_DOCUMENT_MAX_DEPTH + 1)),
            )
            .expect_err("shared raw values beyond the plugin bound must be rejected");
            assert!(error.to_string().contains("limit of 1024"));

            let accepted = nested_value(DEEP_VALUE_DEPTH);
            let expected = to_vec_with_max_depth(&accepted, PLUGIN_DOCUMENT_MAX_DEPTH).unwrap();
            let unique = SessionEntryView::new(
                "entry-unique".to_string(),
                None,
                42,
                SessionEntryKind::Custom,
                accepted,
            )
            .expect("accepted unique raw value");
            assert_eq!(
                to_vec_with_max_depth(&unique.into_raw(), PLUGIN_DOCUMENT_MAX_DEPTH).unwrap(),
                expected,
            );

            let shared = SessionEntryView::new(
                "entry-shared".to_string(),
                None,
                42,
                SessionEntryKind::Custom,
                nested_value(DEEP_VALUE_DEPTH),
            )
            .expect("accepted shared raw value");
            let shared_clone = shared.clone();
            assert_eq!(
                to_vec_with_max_depth(&shared_clone.into_raw(), PLUGIN_DOCUMENT_MAX_DEPTH).unwrap(),
                expected,
            );
            assert_eq!(
                to_vec_with_max_depth(&shared.into_raw(), PLUGIN_DOCUMENT_MAX_DEPTH).unwrap(),
                expected,
            );
        })
        .unwrap()
        .join()
        .unwrap();
}
