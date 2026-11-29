use std::fs;
use std::path::Path;

use pi_session::{
    AgentMessage, HistoryError, LaneRecordEntry, MAIN_LANE, SESSION_SCHEMA_VERSION, SessionEntry,
    SessionFileFormat, SessionHeader, SessionStore, UsageAttribution, aggregate_document_usage,
    import_session_file, inspect_session_file, stage_session_import,
};
use serde_json::{Value, json};

fn error_type_name<T, E>(_: &Result<T, E>) -> &'static str {
    std::any::type_name::<E>()
}

#[test]
fn history_import_apis_return_history_error() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("missing.jsonl");
    let destination = directory.path().join("destination.jsonl");
    let expected = std::any::type_name::<HistoryError>();

    assert_eq!(error_type_name(&inspect_session_file(&source)), expected);
    assert_eq!(
        error_type_name(&stage_session_import(&source, &destination)),
        expected
    );
    assert_eq!(
        error_type_name(&import_session_file(&source, &destination)),
        expected
    );
}

fn write_jsonl(path: &Path, values: &[Value]) {
    let mut contents = values
        .iter()
        .map(|value| serde_json::to_string(value).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    contents.push('\n');
    fs::write(path, contents).unwrap();
}

fn legacy_header(version: u32) -> Value {
    let mut header = json!({
        "type": "session",
        "id": format!("legacy-v{version}"),
        "timestamp": "2025-01-01T00:00:00Z",
        "cwd": "/legacy/workspace",
        "unknownHeader": {"preserve": true}
    });
    if version != 1 {
        header["version"] = json!(version);
    }
    header
}

fn legacy_fixture(version: u32) -> Vec<Value> {
    let header = legacy_header(version);
    let role = if version <= 2 {
        "hookMessage"
    } else {
        "custom"
    };
    if version == 1 {
        return vec![
            header,
            json!({
                "type": "message",
                "timestamp": "2025-01-01T00:00:01Z",
                "message": {
                    "role": "user",
                    "content": "before",
                    "timestamp": 1,
                    "unknownMessage": {"preserve": true}
                }
            }),
            json!({
                "type": "message",
                "timestamp": "2025-01-01T00:00:02Z",
                "message": {"role": role, "content": "after", "timestamp": 2}
            }),
        ];
    }
    vec![
        header,
        json!({
            "type": "message",
            "id": "first",
            "parentId": null,
            "timestamp": "2025-01-01T00:00:01Z",
            "message": {
                "role": "user",
                "content": "before",
                "timestamp": 1,
                "unknownMessage": {"preserve": true}
            }
        }),
        json!({
            "type": "message",
            "id": "second",
            "parentId": "first",
            "timestamp": "2025-01-01T00:00:02Z",
            "message": {"role": role, "content": "after", "timestamp": 2}
        }),
    ]
}

fn source_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(fs::metadata(path).unwrap().permissions().mode())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

#[test]
fn stages_v1_v2_and_v3_non_destructively_and_commits_only_on_request() {
    for version in 1..=3 {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join(format!("v{version}.jsonl"));
        let destination = directory.path().join(format!("v{version}-migrated.jsonl"));
        write_jsonl(&source, &legacy_fixture(version));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&source, fs::Permissions::from_mode(0o640)).unwrap();
        }
        let original = fs::read(&source).unwrap();
        let original_mode = source_mode(&source);

        assert_eq!(
            inspect_session_file(&source).unwrap(),
            SessionFileFormat::Legacy { version }
        );

        {
            let staged = stage_session_import(&source, &destination).unwrap();
            assert!(destination.exists());
            assert_eq!(staged.store().path(), destination);
            assert_eq!(
                staged.report().source_format,
                SessionFileFormat::Legacy { version }
            );
            assert_eq!(staged.report().destination, destination);
            assert_eq!(staged.report().entry_count, 2);

            let document = staged.store().load().unwrap();
            assert_eq!(document.header.version, SESSION_SCHEMA_VERSION);
            assert_eq!(document.header.id, format!("legacy-v{version}"));
            assert_eq!(document.entries.len(), 2);
            assert_eq!(
                document.header.metadata.as_ref().unwrap()["piCodingAgentImport"]["sourceVersion"],
                version
            );
            assert_eq!(
                serde_json::to_value(document.messages().remove(0)).unwrap()["unknownMessage"],
                json!({"preserve": true})
            );
            assert_eq!(document.messages()[1].role(), "custom");
        }

        assert!(
            !destination.exists(),
            "dropping an uncommitted v{version} import must remove its destination"
        );
        assert_eq!(fs::read(&source).unwrap(), original);
        assert_eq!(source_mode(&source), original_mode);

        let staged = stage_session_import(&source, &destination).unwrap();
        let report = staged.commit();
        assert_eq!(report.source_format, SessionFileFormat::Legacy { version });
        assert_eq!(report.destination, destination);
        assert!(destination.exists());
        let (_, document) = SessionStore::open(&destination).unwrap();
        assert_eq!(document.header.id, format!("legacy-v{version}"));
        assert_eq!(fs::read(&source).unwrap(), original);
        assert_eq!(source_mode(&source), original_mode);
    }
}

#[test]
fn stages_v4_as_an_exact_validated_copy() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("native.jsonl");
    let destination = directory.path().join("native-copy.jsonl");
    let store = SessionStore::create(
        &source,
        SessionHeader::new("native-session", directory.path()),
    )
    .unwrap();
    store
        .append_message(
            AgentMessage::custom(json!({
                "role": "user",
                "content": "native",
                "timestamp": 1,
                "unknownMessage": {"preserve": true}
            }))
            .unwrap(),
        )
        .unwrap();
    drop(store);
    let original = fs::read(&source).unwrap();

    assert_eq!(
        inspect_session_file(&source).unwrap(),
        SessionFileFormat::V4
    );
    let staged = stage_session_import(&source, &destination).unwrap();
    assert_eq!(staged.report().source_format, SessionFileFormat::V4);
    assert_eq!(fs::read(&destination).unwrap(), original);
    let report = staged.commit();
    assert_eq!(report.entry_count, 1);
    assert_eq!(fs::read(&destination).unwrap(), original);
    assert_eq!(fs::read(&source).unwrap(), original);
}

#[test]
fn v4_stage_preserves_a_missing_final_newline_until_the_first_append() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("native-no-newline.jsonl");
    let destination = directory.path().join("native-no-newline-copy.jsonl");
    let store = SessionStore::create(
        &source,
        SessionHeader::new("native-session", directory.path()),
    )
    .unwrap();
    store
        .append_message(
            AgentMessage::custom(json!({
                "role": "user",
                "content": "native",
                "timestamp": 1
            }))
            .unwrap(),
        )
        .unwrap();
    drop(store);
    let mut original = fs::read(&source).unwrap();
    assert_eq!(original.pop(), Some(b'\n'));
    fs::write(&source, &original).unwrap();

    let staged = stage_session_import(&source, &destination).unwrap();
    assert_eq!(fs::read(&destination).unwrap(), original);
    staged
        .store()
        .append_message(
            AgentMessage::custom(json!({
                "role": "user",
                "content": "continued",
                "timestamp": 2
            }))
            .unwrap(),
        )
        .unwrap();

    let repaired = fs::read(&destination).unwrap();
    let mut expected_prefix = original.clone();
    expected_prefix.push(b'\n');
    assert!(repaired.starts_with(&expected_prefix));
    assert_eq!(SessionStore::read(&destination).unwrap().entries.len(), 2);
    assert_eq!(fs::read(&source).unwrap(), original);
    staged.commit();
}

#[test]
fn v4_stage_preserves_a_torn_tail_until_the_first_append() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("native-torn-tail.jsonl");
    let destination = directory.path().join("native-torn-tail-copy.jsonl");
    let store = SessionStore::create(
        &source,
        SessionHeader::new("native-session", directory.path()),
    )
    .unwrap();
    store
        .append_message(
            AgentMessage::custom(json!({
                "role": "user",
                "content": "native",
                "timestamp": 1
            }))
            .unwrap(),
        )
        .unwrap();
    drop(store);
    let valid_prefix = fs::read(&source).unwrap();
    let mut original = valid_prefix.clone();
    original.extend_from_slice(b"{\"kind\":\"entry\"");
    fs::write(&source, &original).unwrap();

    let staged = stage_session_import(&source, &destination).unwrap();
    assert_eq!(fs::read(&destination).unwrap(), original);
    staged
        .store()
        .append_message(
            AgentMessage::custom(json!({
                "role": "user",
                "content": "continued",
                "timestamp": 2
            }))
            .unwrap(),
        )
        .unwrap();

    let repaired = fs::read(&destination).unwrap();
    assert!(repaired.starts_with(&valid_prefix));
    for line in repaired
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        serde_json::from_slice::<Value>(line).unwrap();
    }
    assert_eq!(SessionStore::read(&destination).unwrap().entries.len(), 2);
    assert_eq!(fs::read(&source).unwrap(), original);
    staged.commit();
}

#[cfg(unix)]
#[test]
fn dangling_destination_is_never_followed_or_removed() {
    use std::os::unix::fs::symlink;

    for legacy in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.jsonl");
        if legacy {
            write_jsonl(&source, &legacy_fixture(3));
        } else {
            let store = SessionStore::create(
                &source,
                SessionHeader::new("native-session", directory.path()),
            )
            .unwrap();
            store
                .append_message(
                    AgentMessage::custom(json!({
                        "role": "user",
                        "content": "native",
                        "timestamp": 1
                    }))
                    .unwrap(),
                )
                .unwrap();
        }

        let external = directory.path().join("external-owner.jsonl");
        let destination = directory.path().join("destination.jsonl");
        symlink(&external, &destination).unwrap();

        assert!(stage_session_import(&source, &destination).is_err());
        assert!(
            fs::symlink_metadata(&destination)
                .unwrap()
                .file_type()
                .is_symlink(),
            "a refused stage must retain the pre-existing symlink"
        );
        assert!(
            !external.exists(),
            "a refused stage must not follow the symlink and create its target"
        );
    }
}

#[test]
fn v4_stage_uses_destination_permissions_instead_of_copying_readonly_source_permissions() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("readonly-native.jsonl");
    let destination = directory.path().join("writable-stage.jsonl");
    let store = SessionStore::create(
        &source,
        SessionHeader::new("native-session", directory.path()),
    )
    .unwrap();
    store
        .append_message(
            AgentMessage::custom(json!({
                "role": "user",
                "content": "native",
                "timestamp": 1
            }))
            .unwrap(),
        )
        .unwrap();
    drop(store);

    let mut permissions = fs::metadata(&source).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&source, permissions).unwrap();

    let staged = stage_session_import(&source, &destination).unwrap();
    assert!(
        !fs::metadata(&destination).unwrap().permissions().readonly(),
        "the managed copy must remain appendable even when the source is read-only"
    );
    staged
        .store()
        .append_message(
            AgentMessage::custom(json!({
                "role": "user",
                "content": "continued",
                "timestamp": 2
            }))
            .unwrap(),
        )
        .unwrap();
    staged.commit();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    }
    #[cfg(windows)]
    {
        let mut permissions = fs::metadata(&source).unwrap().permissions();
        permissions.set_readonly(false);
        fs::set_permissions(&source, permissions).unwrap();
    }
}

#[test]
fn rollback_does_not_delete_a_replacement_at_the_staged_path() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("legacy.jsonl");
    let destination = directory.path().join("staged.jsonl");
    write_jsonl(&source, &legacy_fixture(3));

    let staged = stage_session_import(&source, &destination).unwrap();
    fs::remove_file(&destination).unwrap();
    fs::write(&destination, b"external replacement\n").unwrap();

    drop(staged);

    assert_eq!(fs::read(&destination).unwrap(), b"external replacement\n");
}

#[test]
fn staged_publication_rejects_path_replacement_and_preserves_the_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("legacy.jsonl");
    let destination = directory.path().join("staged.jsonl");
    let replacement = b"external replacement\n";
    write_jsonl(&source, &legacy_fixture(3));

    let staged = stage_session_import(&source, &destination).unwrap();
    fs::remove_file(&destination).unwrap();
    fs::write(&destination, replacement).unwrap();

    assert!(staged.validate_publication().is_err());
    drop(staged);
    assert_eq!(fs::read(&destination).unwrap(), replacement);
}

#[test]
fn rollback_permanently_retires_the_shared_writer_before_removing_the_stage() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("legacy.jsonl");
    let destination = directory.path().join("staged.jsonl");
    let preserved_inode = directory.path().join("preserved-stage.jsonl");
    write_jsonl(&source, &legacy_fixture(3));

    let staged = stage_session_import(&source, &destination).unwrap();
    let retained_store = staged.store().clone();
    retained_store
        .append_message(
            AgentMessage::custom(json!({
                "role": "user",
                "content": "open the shared writer",
                "timestamp": 3
            }))
            .unwrap(),
        )
        .unwrap();
    fs::hard_link(&destination, &preserved_inode).unwrap();

    drop(staged);

    assert!(
        !destination.exists(),
        "rollback must remove the stage even while another store clone survives"
    );
    fs::rename(&preserved_inode, &destination).unwrap();
    let error = retained_store
        .append_message(
            AgentMessage::custom(json!({
                "role": "user",
                "content": "must never reopen a rolled-back journal",
                "timestamp": 4
            }))
            .unwrap(),
        )
        .unwrap_err();
    assert!(
        matches!(&error, HistoryError::Io(error) if error.kind() == std::io::ErrorKind::BrokenPipe),
        "restoring the same staged inode must not revive a retired writer: {error:?}"
    );
}

#[test]
fn compatibility_wrapper_stages_then_commits() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("legacy.jsonl");
    let destination = directory.path().join("imported.jsonl");
    write_jsonl(&source, &legacy_fixture(3));

    let report = import_session_file(&source, &destination).unwrap();

    assert_eq!(
        report.source_format,
        SessionFileFormat::Legacy { version: 3 }
    );
    assert!(destination.exists());
    SessionStore::open(&destination).unwrap();
}

#[test]
fn failed_or_refused_staging_is_failure_clean() {
    let directory = tempfile::tempdir().unwrap();
    let valid = directory.path().join("valid.jsonl");
    write_jsonl(&valid, &legacy_fixture(3));

    let existing = directory.path().join("existing.jsonl");
    fs::write(&existing, b"external owner\n").unwrap();
    assert!(stage_session_import(&valid, &existing).is_err());
    assert_eq!(fs::read(&existing).unwrap(), b"external owner\n");

    let unsupported = directory.path().join("unsupported.jsonl");
    write_jsonl(&unsupported, &[legacy_header(9)]);
    let unsupported_destination = directory.path().join("unsupported-v4.jsonl");
    assert!(stage_session_import(&unsupported, &unsupported_destination).is_err());
    assert!(!unsupported_destination.exists());
    assert!(matches!(
        inspect_session_file(&unsupported),
        Err(HistoryError::UnsupportedSchema(9))
    ));

    let malformed = directory.path().join("malformed.jsonl");
    fs::write(
        &malformed,
        b"{\"type\":\"session\",\"version\":3,\"id\":\"bad\",\"timestamp\":\"2025-01-01T00:00:00Z\",\"cwd\":\"/tmp\"}\nnot-json\n",
    )
    .unwrap();
    let malformed_destination = directory.path().join("malformed-v4.jsonl");
    assert!(stage_session_import(&malformed, &malformed_destination).is_err());
    assert!(!malformed_destination.exists());
}

#[test]
fn imports_v3_usage_tree_node_once_into_v4_adjustment_accounting() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("usage-v3.jsonl");
    let destination = directory.path().join("usage-v4.jsonl");
    write_jsonl(
        &source,
        &[
            legacy_header(3),
            json!({
                "type": "usage",
                "id": "usage-node",
                "parentId": null,
                "timestamp": "2025-01-01T00:00:01Z",
                "kind": "cache_warm",
                "provider": "anthropic",
                "model": "claude-fixture",
                "note": "warm retained prefix",
                "usage": {
                    "input": 11,
                    "output": 2,
                    "cacheRead": 3,
                    "cacheWrite": 4,
                    "totalTokens": 20,
                    "cost": {
                        "input": 0.1,
                        "output": 0.2,
                        "cacheRead": 0.3,
                        "cacheWrite": 0.4,
                        "total": 1.0
                    }
                }
            }),
            json!({
                "type": "message",
                "id": "child",
                "parentId": "usage-node",
                "timestamp": "2025-01-01T00:00:02Z",
                "message": {"role": "user", "content": "after usage", "timestamp": 2}
            }),
        ],
    );
    let original = fs::read(&source).unwrap();

    let staged = stage_session_import(&source, &destination).unwrap();
    let document = staged.store().load().unwrap();

    assert_eq!(document.entries.len(), 2);
    assert_eq!(document.entries[0].id, "usage-node");
    let SessionEntry::Custom(legacy_usage) = &document.entries[0].entry else {
        panic!("legacy usage node must remain in the imported tree");
    };
    assert_eq!(legacy_usage.custom_type, "pi.coding-agent.legacy.usage");
    assert_eq!(legacy_usage.data.as_ref().unwrap()["kind"], "cache_warm");
    assert_eq!(document.entries[1].parent_id.as_deref(), Some("usage-node"));
    assert_eq!(
        document
            .lanes
            .iter()
            .find(|lane| lane.lane == MAIN_LANE)
            .and_then(|lane| lane.leaf_id.as_deref()),
        Some("child")
    );

    let usage_records = document
        .records
        .iter()
        .filter_map(|record| match &record.record {
            LaneRecordEntry::Usage(usage) => Some(usage),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(usage_records.len(), 1);
    assert_eq!(usage_records[0].usage.input, 11);
    assert_eq!(usage_records[0].usage.output, 2);
    assert_eq!(usage_records[0].usage.cache_read, 3);
    assert_eq!(usage_records[0].usage.cache_write, 4);
    assert_eq!(usage_records[0].usage.total_tokens, 20);
    assert_eq!(usage_records[0].usage.cost.total, 1.0);
    let UsageAttribution::Adjustment {
        run_id,
        entry_id,
        details,
    } = &usage_records[0].attribution
    else {
        panic!("legacy usage must be imported as an adjustment");
    };
    assert_eq!(run_id, &None);
    assert_eq!(entry_id.as_deref(), Some("usage-node"));
    assert_eq!(
        details.as_ref().unwrap(),
        &json!({
            "kind": "cache_warm",
            "provider": "anthropic",
            "model": "claude-fixture",
            "note": "warm retained prefix"
        })
    );

    let total = aggregate_document_usage(&document);
    assert_eq!(total.input, 11);
    assert_eq!(total.output, 2);
    assert_eq!(total.cache_read, 3);
    assert_eq!(total.cache_write, 4);
    assert_eq!(total.total_tokens, 20);
    assert_eq!(total.cost.total, 1.0);
    assert_eq!(fs::read(&source).unwrap(), original);
    staged.commit();
}

#[test]
fn preserves_unknown_legacy_entries_and_tree_facts() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("unknown-v3.jsonl");
    let destination = directory.path().join("unknown-v4.jsonl");
    write_jsonl(
        &source,
        &[
            legacy_header(3),
            json!({
                "type": "message",
                "id": "a",
                "parentId": null,
                "timestamp": "2025-01-01T00:00:01Z",
                "message": {"role": "user", "content": "hello", "timestamp": 1}
            }),
            json!({
                "type": "future_entry",
                "id": "b",
                "parentId": "a",
                "timestamp": "2025-01-01T00:00:02Z",
                "future": {"preserve": true}
            }),
            json!({
                "type": "label",
                "id": "c",
                "parentId": "b",
                "timestamp": "2025-01-01T00:00:03Z",
                "targetId": "a",
                "label": "start"
            }),
            json!({
                "type": "session_info",
                "id": "d",
                "parentId": "c",
                "timestamp": "2025-01-01T00:00:04Z",
                "name": "Imported"
            }),
        ],
    );

    let staged = stage_session_import(&source, &destination).unwrap();
    let document = staged.store().load().unwrap();
    assert_eq!(document.labels.get("a").map(String::as_str), Some("start"));
    assert_eq!(document.name.as_deref(), Some("Imported"));
    let SessionEntry::Custom(unknown) = &document.entries[1].entry else {
        panic!("unknown legacy entry must be retained as custom data");
    };
    assert_eq!(unknown.custom_type, "pi.coding-agent.legacy.future_entry");
    assert_eq!(
        unknown.data.as_ref().unwrap()["future"],
        json!({"preserve": true})
    );
}
