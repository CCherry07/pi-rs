use std::sync::Arc;

use pi_core::json::{
    from_str_with_max_depth, semantically_equal_with_max_depth, to_value_with_max_depth,
    to_vec_with_max_depth,
};
use pi_core::session::{AgentMessage, SessionEntry, SessionRecord};
use serde_json::{Value, json};

fn nested_value(depth: usize) -> Value {
    from_str_with_max_depth(
        &format!("{}0{}", "[".repeat(depth), "]".repeat(depth)),
        depth,
    )
    .unwrap()
}

#[test]
fn compact_message_releases_unselected_replay_bytes_and_preserves_wire_fields() {
    let expected = json!({
        "role": "user",
        "content": [{"type": "text", "text": "hello", "extension": {"kept": true}}],
        "timestamp": 1,
        "piRs": {"displayText": "original input"},
        "unknown": [1, 2, 3]
    });
    let mut bytes = vec![b' '; 1024 * 1024];
    let start = bytes.len();
    bytes.extend(serde_json::to_vec(&expected).unwrap());
    let range = start..bytes.len();
    let source = Arc::new(bytes);
    let weak_source = Arc::downgrade(&source);
    let original = AgentMessage::from_shared_raw_json(source.clone(), range).unwrap();
    let compact = original.compact_replay_source_with_max_depth(8).unwrap();

    assert_eq!(compact.as_standard(), original.as_standard());
    assert_eq!(compact.display_text(), Some("original input"));
    assert_eq!(serde_json::to_value(&compact).unwrap(), expected);
    assert!(!compact.shares_replay_source_with(&original));
    drop(original);
    drop(source);
    assert!(weak_source.upgrade().is_none());
    assert_eq!(serde_json::to_value(compact).unwrap(), expected);
}

#[test]
fn shared_record_detachment_releases_a_deep_original_replay_buffer() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let mut expected = json!({
                "role": "user",
                "content": [{"type": "text", "text": "retained"}],
                "timestamp": 2,
                "unknown": {"preserved": true}
            });
            expected
                .as_object_mut()
                .unwrap()
                .insert("deepUnknown".into(), nested_value(512));
            let mut bytes = vec![b' '; 1024 * 1024];
            let start = bytes.len();
            bytes.extend(to_vec_with_max_depth(&expected, 520).unwrap());
            let range = start..bytes.len();
            let source = Arc::new(bytes);
            let weak_source = Arc::downgrade(&source);
            let message =
                AgentMessage::from_shared_raw_json_with_max_depth(Arc::clone(&source), range, 520)
                    .unwrap();
            let record = Arc::new(SessionRecord {
                id: "entry-1".into(),
                seq: 1,
                parent_id: None,
                timestamp_ms: 2,
                entry: Arc::new(SessionEntry::message(message)),
            });

            let SessionEntry::Message(message_entry) = record.entry.as_ref() else {
                panic!("the fixture must remain a message entry");
            };
            let detached = message_entry
                .message
                .compact_replay_source_with_max_depth(520)
                .unwrap();
            assert!(!detached.shares_replay_source_with(&message_entry.message));
            let detached_record = Arc::new(SessionRecord {
                id: record.id.clone(),
                seq: record.seq,
                parent_id: record.parent_id.clone(),
                timestamp_ms: record.timestamp_ms,
                entry: Arc::new(SessionEntry::message(detached)),
            });

            drop(record);
            drop(source);
            assert!(weak_source.upgrade().is_none());

            let SessionEntry::Message(message_entry) = detached_record.entry.as_ref() else {
                panic!("the detached record must remain a message entry");
            };
            let detached_value = to_value_with_max_depth(&message_entry.message, 520).unwrap();
            assert!(semantically_equal_with_max_depth(&detached_value, &expected, 520).unwrap());
        })
        .unwrap()
        .join()
        .unwrap();
}
