use std::sync::Arc;

use pi_agent::AgentOptions;
use pi_core::Usage;
use pi_runtime::PiRuntime;
use pi_session::{
    AgentMessage, AgentSession, AgentSessionEvent, AgentSessionOptions, BranchQuery,
    CompactionEntry, CustomEntry, EntryOrder, EntryQuery, ForkOptions, LaneRecord, LaneRecordEntry,
    LogItem, MAIN_LANE, NewLaneRecord, OperationIntent, ProvisionedEntry, QueueKind,
    RecordLogCorruptionReason, RecordLogSlice, RecordQuery, SessionContextBuildOptions,
    SessionEntry, SessionHeader, SessionMutation, SessionRecord, SessionStore, SharedSessionEntry,
    SystemMessageSnapshot, ToolReplay, project_session_entries, validate_record_log,
};
use pi_test_support::ScriptedProviderPlugin;
use serde_json::{Map, Value, json};

fn raw_json(value: Value) -> Arc<serde_json::value::RawValue> {
    Arc::from(serde_json::value::to_raw_value(&value).unwrap())
}

fn deep_object(depth: usize) -> Value {
    let mut value = json!({"leaf": true});
    for index in (0..depth).rev() {
        let mut object = Map::new();
        object.insert(format!("level-{index}"), value);
        value = Value::Object(object);
    }
    value
}

fn deep_raw_object(depth: usize) -> Arc<serde_json::value::RawValue> {
    let mut encoded = String::with_capacity(depth * 2 + 10);
    encoded.push_str("{\"deep\":");
    encoded.extend(std::iter::repeat_n('[', depth));
    encoded.push('0');
    encoded.extend(std::iter::repeat_n(']', depth));
    encoded.push('}');
    pi_core::json::parse_raw_value(encoded.as_bytes()).unwrap()
}

#[test]
fn replay_preserves_deep_header_metadata_and_main_lane_custom_data() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("deep-open-json.jsonl");
    let deep = deep_raw_object(10_000);
    let mut header = SessionHeader::new("deep-open-json", directory.path());
    header.metadata = Some(Arc::clone(&deep));
    let store = SessionStore::create(&path, header).unwrap();
    store
        .append_custom_entry("deep", Some(Arc::clone(&deep)))
        .unwrap();

    let replayed = SessionStore::read(&path).unwrap();
    assert_eq!(replayed.header.metadata.unwrap().get(), deep.get());
    let entry = replayed
        .entries
        .iter()
        .find(|record| {
            matches!(
                record.entry.as_ref(),
                SessionEntry::Custom(custom) if custom.custom_type == "deep"
            )
        })
        .unwrap();
    let SessionEntry::Custom(custom) = entry.entry.as_ref() else {
        panic!("expected custom entry");
    };
    assert_eq!(custom.data.as_ref().unwrap().get(), deep.get());
}

fn custom_entry(custom_type: &str, data: Value) -> SharedSessionEntry {
    Arc::new(SessionEntry::Custom(CustomEntry {
        custom_type: custom_type.to_string(),
        data: Some(raw_json(data)),
    }))
}

async fn in_memory_session() -> (tempfile::TempDir, Arc<AgentSession>) {
    let directory = tempfile::tempdir().unwrap();
    let runtime = PiRuntime::builder()
        .provider_plugin(ScriptedProviderPlugin::scripted([]))
        .agent_options(AgentOptions {
            cwd: directory.path().to_path_buf(),
            provider_id: "scripted".into(),
            model_id: "test".into(),
            ..AgentOptions::default()
        })
        .build()
        .unwrap();
    let session = AgentSession::create(
        runtime,
        directory.path().join("memory.jsonl"),
        AgentSessionOptions::default(),
    )
    .await
    .unwrap();
    (directory, session)
}

#[tokio::test]
async fn append_shares_one_record_across_mutation_state_document_query_projection_and_event() {
    let (_directory, session) = in_memory_session().await;
    let mut events = session.subscribe().events;

    let committed = session
        .append_custom_record("deep", Some(raw_json(deep_object(512))))
        .unwrap();
    let published = loop {
        let event = events.recv().await.unwrap().event;
        if let AgentSessionEvent::EntryAppended { entry, .. } = event {
            break entry;
        }
    };
    assert!(Arc::ptr_eq(&committed, &published));

    let from_state = session.history().get_entry(&committed.id).unwrap();
    assert!(Arc::ptr_eq(&committed, &from_state));

    let document = session.history().shared_document().unwrap();
    let from_document = document
        .entries
        .iter()
        .find(|entry| entry.id == committed.id)
        .unwrap();
    assert!(Arc::ptr_eq(&committed, from_document));

    let from_log = document
        .log
        .iter()
        .find_map(|item| match item {
            LogItem::Entry { entry, .. } if entry.id == committed.id => Some(entry),
            _ => None,
        })
        .unwrap();
    assert!(Arc::ptr_eq(&committed, from_log));

    let from_query = session
        .history()
        .find_entries(&EntryQuery {
            custom_type: Some("deep".into()),
            order: EntryOrder::OldestFirst,
            ..EntryQuery::default()
        })
        .unwrap()
        .pop()
        .unwrap();
    assert!(Arc::ptr_eq(&committed, &from_query));

    let branch = session
        .history()
        .find_entries_on_branch(&BranchQuery {
            entries: EntryQuery {
                order: EntryOrder::OldestFirst,
                ..EntryQuery::default()
            },
            ..BranchQuery::default()
        })
        .unwrap();
    let projected =
        project_session_entries(&branch, &SessionContextBuildOptions::default()).unwrap();
    let source = projected
        .iter()
        .find(|entry| entry.source_entry.id == committed.id)
        .unwrap();
    assert!(Arc::ptr_eq(&committed, &source.source_entry));

    let snapshot = session.history().main_branch_snapshot().unwrap();
    let from_mutation = snapshot
        .iter()
        .find_map(|mutation| match mutation {
            SessionMutation::Entry { record, .. } if record.id == committed.id => Some(record),
            _ => None,
        })
        .unwrap();
    assert!(!Arc::ptr_eq(&committed, from_mutation));
    assert!(Arc::ptr_eq(&committed.entry, &from_mutation.entry));
}

#[test]
fn lane_append_shares_one_record_across_mutation_state_document_and_query() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("lane.jsonl");
    let store = SessionStore::create(&path, SessionHeader::new("lane", directory.path())).unwrap();
    let assistant = AgentMessage::custom(raw_json(json!({
        "role": "assistant",
        "content": [{"type": "toolCall", "id": "call-1", "name": "deep", "arguments": {}}],
        "provider": "scripted",
        "api": "scripted",
        "model": "test",
        "usage": Usage::default(),
        "stopReason": "toolUse",
        "timestamp": 1
    })))
    .unwrap();
    let assistant_id = store.append_message(assistant).unwrap();
    let deep_open_data = deep_raw_object(100_000);
    store
        .append_record(NewLaneRecord {
            id: "run-1".into(),
            lane: MAIN_LANE.into(),
            record: Arc::new(LaneRecordEntry::OperationStarted {
                source_leaf_id: None,
                intent: OperationIntent::Run {
                    original_prompt: Vec::new(),
                    initial_messages: Vec::new(),
                    system_prompt_override: None,
                    resume_data: Some(Arc::clone(&deep_open_data)),
                },
            }),
        })
        .unwrap();
    let committed = store
        .append_record(NewLaneRecord {
            id: "tool-1".into(),
            lane: MAIN_LANE.into(),
            record: Arc::new(LaneRecordEntry::ToolStarted {
                run_id: "run-1".into(),
                assistant_entry_id: assistant_id,
                tool_index: 0,
                tool_call_id: "call-1".into(),
                tool_name: "deep".into(),
                effective_args: Arc::clone(&deep_open_data),
                result_entry_id: "result-1".into(),
                replay: ToolReplay::Never,
            }),
        })
        .unwrap();

    let document = store.shared_document().unwrap();
    let from_document = document
        .records
        .iter()
        .find(|record| record.id == committed.id)
        .unwrap();
    assert!(Arc::ptr_eq(&committed, from_document));
    let from_log = document
        .log
        .iter()
        .find_map(|item| match item {
            LogItem::Record { record, .. } if record.id == committed.id => Some(record),
            _ => None,
        })
        .unwrap();
    assert!(Arc::ptr_eq(&committed, from_log));
    let from_query = store
        .find_records(&RecordQuery {
            run_id: Some("run-1".into()),
            order: EntryOrder::OldestFirst,
            ..RecordQuery::default()
        })
        .unwrap()
        .into_iter()
        .find(|record| record.id == committed.id)
        .unwrap();
    assert!(Arc::ptr_eq(&committed, &from_query));

    let replayed = SessionStore::read(&path).unwrap();
    let replayed_run = replayed
        .records
        .iter()
        .find(|record| record.id == "run-1")
        .unwrap();
    let LaneRecordEntry::OperationStarted {
        intent:
            OperationIntent::Run {
                resume_data: Some(replayed_resume),
                ..
            },
        ..
    } = replayed_run.record.as_ref()
    else {
        panic!("expected run operation record")
    };
    assert_eq!(replayed_resume.get(), deep_open_data.get());
    let replayed = replayed
        .records
        .iter()
        .find(|record| record.id == committed.id)
        .unwrap();
    let LaneRecordEntry::ToolStarted {
        effective_args: replayed_args,
        ..
    } = replayed.record.as_ref()
    else {
        panic!("expected tool_started record")
    };
    assert_eq!(replayed_args.get(), deep_open_data.get());
}

#[test]
fn fork_renumbers_envelopes_but_shares_ordinary_entries() {
    let directory = tempfile::tempdir().unwrap();
    let source = SessionStore::create(
        directory.path().join("source.jsonl"),
        SessionHeader::new("source", directory.path()),
    )
    .unwrap();
    source
        .append_entry(
            ProvisionedEntry {
                id: "one".into(),
                entry: custom_entry("one", json!({"value": 1})),
            },
            MAIN_LANE,
        )
        .unwrap();
    source
        .append_entry(
            ProvisionedEntry {
                id: "two".into(),
                entry: custom_entry("two", json!({"value": 2})),
            },
            MAIN_LANE,
        )
        .unwrap();
    source
        .append_message(pi_core::Message::User(pi_core::UserMessage::text(
            "fresh message",
            3,
        )))
        .unwrap();
    let source_entries = source.branch_entries().unwrap();

    let fork = source
        .fork(
            directory.path().join("fork.jsonl"),
            SessionHeader::new("fork", directory.path()),
            &ForkOptions::Tree,
        )
        .unwrap();
    let fork_entries = fork.branch_entries().unwrap();
    assert_eq!(fork_entries.len(), source_entries.len());
    for (index, (source, fork)) in source_entries.iter().zip(&fork_entries).enumerate() {
        assert_eq!(fork.seq, index as u64 + 1);
        assert!(!Arc::ptr_eq(source, fork));
        assert!(Arc::ptr_eq(&source.entry, &fork.entry));
    }
}

#[test]
fn fork_detaches_replay_backing_without_mutating_the_source() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("source.jsonl");
    let store =
        SessionStore::create(&path, SessionHeader::new("source", directory.path())).unwrap();
    store
        .append_message(pi_core::Message::User(pi_core::UserMessage::text(
            "hello", 1,
        )))
        .unwrap();
    drop(store);

    let source = SessionStore::open_handle(&path).unwrap();
    let source_record = source.branch_entries().unwrap().pop().unwrap();
    let SessionEntry::Message(source_entry) = source_record.entry.as_ref() else {
        panic!("expected message")
    };
    let source_message_before = source_entry.message.clone();
    assert!(
        source_entry
            .message
            .shares_replay_source_with(&source_message_before)
    );

    let fork = source
        .fork(
            directory.path().join("fork.jsonl"),
            SessionHeader::new("fork", directory.path()),
            &ForkOptions::Tree,
        )
        .unwrap();
    let fork_record = fork.branch_entries().unwrap().pop().unwrap();
    let SessionEntry::Message(fork_entry) = fork_record.entry.as_ref() else {
        panic!("expected message")
    };
    assert!(!Arc::ptr_eq(&source_record, &fork_record));
    assert!(!Arc::ptr_eq(&source_record.entry, &fork_record.entry));
    assert_eq!(
        serde_json::to_value(&source_entry.message).unwrap(),
        serde_json::to_value(&fork_entry.message).unwrap()
    );
    assert!(
        source_entry
            .message
            .shares_replay_source_with(&source_message_before)
    );
    assert!(
        !source_entry
            .message
            .shares_replay_source_with(&fork_entry.message)
    );
}

#[test]
fn queued_compaction_timestamp_binding_keeps_the_draft_immutable() {
    let directory = tempfile::tempdir().unwrap();
    let store = SessionStore::create(
        directory.path().join("compaction.jsonl"),
        SessionHeader::new("compaction", directory.path()),
    )
    .unwrap();
    let snapshot = SystemMessageSnapshot::new(
        AgentMessage::custom(raw_json(
            json!({"role":"system", "content":"system", "timestamp":7}),
        ))
        .unwrap(),
    )
    .unwrap();
    let draft = Arc::new(SessionEntry::Compaction(CompactionEntry {
        first_kept_entry_id: None,
        from_hook: None,
        system_message: Some(snapshot),
        summary: "summary".into(),
        retained_tail: Vec::new(),
        retained_entry_ids: Vec::new(),
        tokens_before: 10,
        details: None,
        usage: None,
    }));
    let unchanged = pi_session::normalize_entry_for_commit(&draft, 7).unwrap();
    assert!(Arc::ptr_eq(&draft, &unchanged));

    let committed = store
        .append_entry(
            ProvisionedEntry {
                id: "compaction".into(),
                entry: draft.clone(),
            },
            MAIN_LANE,
        )
        .unwrap();

    let SessionEntry::Compaction(draft_compaction) = draft.as_ref() else {
        unreachable!()
    };
    let SessionEntry::Compaction(committed_compaction) = committed.entry.as_ref() else {
        unreachable!()
    };
    let draft_timestamp = serde_json::to_value(
        draft_compaction
            .system_message
            .as_ref()
            .unwrap()
            .as_message(),
    )
    .unwrap()["timestamp"]
        .as_i64();
    let committed_timestamp = serde_json::to_value(
        committed_compaction
            .system_message
            .as_ref()
            .unwrap()
            .as_message(),
    )
    .unwrap()["timestamp"]
        .as_i64();
    assert_eq!(draft_timestamp, Some(7));
    assert_eq!(committed_timestamp, Some(committed.timestamp_ms));
    assert!(!Arc::ptr_eq(&draft, &committed.entry));
}

fn custom_record(id: &str, seq: u64, data: Value) -> Arc<SessionRecord> {
    Arc::new(SessionRecord {
        id: id.into(),
        seq,
        parent_id: None,
        timestamp_ms: 1,
        entry: custom_entry("semantic", data),
        raw: None,
    })
}

fn queued_record(id: &str, seq: u64, target: ProvisionedEntry) -> Arc<LaneRecord> {
    Arc::new(LaneRecord {
        id: id.into(),
        seq,
        lane: MAIN_LANE.into(),
        timestamp_ms: 1,
        record: Arc::new(LaneRecordEntry::QueueEnqueued {
            queue: QueueKind::NextRun,
            run_id: None,
            target,
        }),
    })
}

fn reordered_nested_object(reverse: bool) -> Value {
    let mut nested = Map::new();
    let mut root = Map::new();
    if reverse {
        nested.insert("right".into(), json!({"two": 2}));
        nested.insert("left".into(), json!({"one": 1}));
        root.insert("second".into(), Value::Object(nested));
        root.insert("first".into(), json!(1));
    } else {
        nested.insert("left".into(), json!({"one": 1}));
        nested.insert("right".into(), json!({"two": 2}));
        root.insert("first".into(), json!(1));
        root.insert("second".into(), Value::Object(nested));
    }
    Value::Object(root)
}

#[test]
fn reducer_distinguishes_reordered_nested_object_keys() {
    let actual = custom_record("entry", 1, reordered_nested_object(false));
    let target = ProvisionedEntry {
        id: "entry".into(),
        entry: custom_entry("semantic", reordered_nested_object(true)),
    };
    let queued = queued_record("queue", 2, target);
    let error = validate_record_log(&RecordLogSlice {
        lane: MAIN_LANE.into(),
        open_operations: Vec::new(),
        records: vec![queued],
        entries: vec![actual],
    })
    .unwrap_err();
    assert_eq!(
        error.reason,
        RecordLogCorruptionReason::ProvisionedEntryMismatch
    );
}

#[test]
fn custom_projector_ignores_deep_open_details_during_context_projection() {
    let record = custom_record("entry", 1, json!({"value": true}));
    let mut options = SessionContextBuildOptions::default();
    options.entry_projectors.insert(
        "semantic".into(),
        Arc::new(|_, _, _| {
            vec![
                AgentMessage::custom(raw_json(json!({
                    "role": "custom",
                    "content": "deep",
                    "details": deep_object(1100),
                    "timestamp": 1
                })))
                .unwrap(),
            ]
        }),
    );
    let projected = project_session_entries(&[record], &options).unwrap();
    assert_eq!(projected.len(), 1);
    assert_eq!(projected[0].messages.len(), 1);
    assert_eq!(projected[0].messages[0].role(), "custom");
}

#[test]
fn reducer_validates_matching_deep_records() {
    let actual = custom_record("entry", 1, deep_object(1100));
    let target = ProvisionedEntry {
        id: "entry".into(),
        entry: custom_entry("semantic", deep_object(1100)),
    };
    let queued = queued_record("queue", 2, target);
    validate_record_log(&RecordLogSlice {
        lane: MAIN_LANE.into(),
        open_operations: Vec::new(),
        records: vec![queued],
        entries: vec![actual],
    })
    .unwrap();
}

#[test]
fn final_deep_record_owner_drops_on_a_two_megabyte_stack() {
    std::thread::Builder::new()
        .name("deep-record-drop".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let entry = custom_entry("deep", deep_object(512));
            let record = Arc::new(SessionRecord {
                id: "deep".into(),
                seq: 1,
                parent_id: None,
                timestamp_ms: 1,
                entry,
                raw: None,
            });
            drop(record);
        })
        .unwrap()
        .join()
        .unwrap();
}
