//! Local Pi v4 `.jsonl` session file helpers built on [`pi_session_store`].

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pi_session_store::{
    ForkOptions, HistoryError, JsonlTailRepair, LoadedSessionJournal, SESSION_SCHEMA_VERSION,
    SessionDocument, SessionHeader, SessionStore, SessionTranscript, decode_jsonl_bytes,
    decode_jsonl_transcript_bytes, validate_header, write_json_line,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::backend::JsonlJournalBackend;
use crate::writer::{JournalWriter, PendingTailRepair};

/// File-oriented metadata for a local `.jsonl` session log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonlSessionMetadata {
    pub id: String,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    pub path: PathBuf,
    pub modified_at: f64,
    pub source_format: u32,
    pub parent_session_id: Option<String>,
    pub metadata: Option<Arc<RawValue>>,
}

impl PartialEq for JsonlSessionMetadata {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.created_at == other.created_at
            && self.cwd == other.cwd
            && self.path == other.path
            && self.modified_at == other.modified_at
            && self.source_format == other.source_format
            && self.parent_session_id == other.parent_session_id
            && optional_raw_eq(&self.metadata, &other.metadata)
    }
}

fn optional_raw_eq(left: &Option<Arc<RawValue>>, right: &Option<Arc<RawValue>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.get() == right.get(),
        (None, None) => true,
        _ => false,
    }
}

/// Creates and immediately materializes a Pi v4 `.jsonl` session file on disk.
pub fn create_jsonl(
    path: impl Into<PathBuf>,
    header: SessionHeader,
) -> Result<SessionStore, HistoryError> {
    validate_header(&header)?;
    let path = path.into();
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .create_new(true)
        .append(true)
        .open(&path)?;
    write_json_line(&mut file, &header, 1)?;
    file.sync_all()?;
    let writer = JournalWriter::created(file)?;
    SessionStore::with_backend(
        header,
        Box::new(JsonlJournalBackend::materialized(path, writer)),
    )
}

/// Creates a deferred Pi v4 `.jsonl` session log whose file is written only when
/// [`SessionStore::materialize`] is called.
pub fn create_deferred_jsonl(
    path: impl Into<PathBuf>,
    header: SessionHeader,
) -> Result<SessionStore, HistoryError> {
    validate_header(&header)?;
    let backend = JsonlJournalBackend::deferred(path)?;
    SessionStore::with_backend(header, Box::new(backend))
}

/// Opens and repairs (if needed) a persisted `.jsonl` session log and loads its document.
pub fn open_jsonl(
    path: impl Into<PathBuf>,
) -> Result<(SessionStore, SessionDocument), HistoryError> {
    let store = open_jsonl_handle(path)?;
    let document = store.load()?;
    Ok((store, document))
}

/// Opens and validates a persisted `.jsonl` session log without cloning an immediate
/// [`SessionDocument`] snapshot.
pub fn open_jsonl_handle(path: impl Into<PathBuf>) -> Result<SessionStore, HistoryError> {
    open_jsonl_handle_with_tail_policy(path.into(), false)
}

/// Reads a coherent v4 document without modifying the source `.jsonl` file.
pub fn read_jsonl(path: impl AsRef<Path>) -> Result<SessionDocument, HistoryError> {
    let bytes = Arc::from(std::fs::read(path.as_ref())?);
    let decoded = decode_jsonl_bytes(bytes)?;
    Ok(decoded.into_document())
}

/// Reads history for display without preparing a runtime or modifying the `.jsonl` file.
pub fn read_jsonl_transcript(path: impl AsRef<Path>) -> Result<SessionTranscript, HistoryError> {
    let bytes = Arc::from(std::fs::read(path.as_ref())?);
    decode_jsonl_transcript_bytes(bytes)
}

/// Forks `source` to an explicit destination `.jsonl` path.
pub fn fork_jsonl_to_path(
    source: &SessionStore,
    target_path: impl AsRef<Path>,
    header: SessionHeader,
    options: &ForkOptions,
) -> Result<SessionStore, HistoryError> {
    let target_path = target_path.as_ref().to_path_buf();
    let is_persistent = source.is_persistent();
    let is_materialized = source.is_materialized();
    source.fork_into(header, options, move |header, mutations| {
        if !is_persistent {
            return Ok(None);
        }
        if !is_materialized {
            return Err(HistoryError::Storage(
                "session has not been saved yet; wait for the first assistant response".to_string(),
            ));
        }
        let backend = JsonlJournalBackend::write_fork_to_path(&target_path, header, mutations)?;
        Ok(Some(Box::new(backend)))
    })
}

/// Builds file-oriented [`JsonlSessionMetadata`] from a [`SessionStore`].
pub fn jsonl_metadata(store: &SessionStore) -> Result<JsonlSessionMetadata, HistoryError> {
    let summary = store.summary()?;
    let header = store.header();
    Ok(JsonlSessionMetadata {
        id: summary.id,
        created_at: summary.created_at,
        cwd: header.wire_field_as::<PathBuf>("cwd").ok().flatten(),
        path: summary.session_file.unwrap_or_default(),
        modified_at: summary.modified_at,
        source_format: SESSION_SCHEMA_VERSION,
        parent_session_id: summary.parent_session_id,
        metadata: summary.metadata,
    })
}

pub(crate) fn read_jsonl_mutations(path: &Path) -> Result<LoadedSessionJournal, HistoryError> {
    let bytes = Arc::from(std::fs::read(path)?);
    let decoded = decode_jsonl_bytes(bytes)?;
    let modified_at_ms = file_modified_at(path).ok();
    let store = SessionStore::from_decoded(decoded, modified_at_ms.unwrap_or(0.0), None)?;
    let header = store.header();
    let mutations = store.main_branch_snapshot()?;
    let _ = mutations;
    // Re-decode cleanly via the full document log to preserve every lane and record.
    let re_encoded = store.encode_jsonl()?;
    let mut parsed_mutations = Vec::new();
    for line in re_encoded.lines().skip(1) {
        let raw = pi_core::json::parse_raw_value(line.as_bytes()).map_err(|error| {
            HistoryError::Storage(format!("failed to re-read encoded JSONL mutation: {error}"))
        })?;
        let mutation = pi_session_store::decode_mutation_raw(raw).map_err(|error| {
            HistoryError::Storage(format!("failed to decode JSONL mutation: {error}"))
        })?;
        parsed_mutations.push(mutation);
    }
    Ok(LoadedSessionJournal {
        header,
        mutations: parsed_mutations,
        modified_at_ms,
    })
}

/// Validates the exact create-only staging handle and transfers that same
/// filesystem object into the shared writer without reopening its path.
pub(crate) fn open_created_handle_preserving_bytes(
    path: impl Into<PathBuf>,
    file: std::fs::File,
    expected_identity: &same_file::Handle,
) -> Result<SessionStore, HistoryError> {
    let path = path.into();
    let file_identity = same_file::Handle::from_file(file.try_clone()?)?;
    if file_identity != *expected_identity
        || same_file::Handle::from_path(&path)? != *expected_identity
    {
        return Err(HistoryError::Storage(
            "staged session destination changed before validation".to_string(),
        ));
    }
    let decoded = decode_file_from_handle(&file)?;
    if same_file::Handle::from_path(&path)? != *expected_identity {
        return Err(HistoryError::Storage(
            "staged session destination changed during validation".to_string(),
        ));
    }
    let pending = pending_tail_repair(decoded.tail_repair)?;
    let modified_at = metadata_modified_at(&file.metadata()?);
    let writer =
        JournalWriter::created_with_identity_and_tail_repair(file, expected_identity, pending)?;
    writer.validate_staged_identity(&path, expected_identity)?;
    SessionStore::from_decoded(
        decoded,
        modified_at,
        Some(Box::new(JsonlJournalBackend::materialized(path, writer))),
    )
}

fn open_jsonl_handle_with_tail_policy(
    path: PathBuf,
    defer_tail_repair: bool,
) -> Result<SessionStore, HistoryError> {
    let bytes = Arc::from(std::fs::read(&path)?);
    let decoded = decode_jsonl_bytes(bytes)?;
    let modified_at = file_modified_at(&path)?;
    let writer = if defer_tail_repair {
        let pending = pending_tail_repair(decoded.tail_repair)?;
        JournalWriter::unopened_with_tail_repair(&path, pending)?
    } else {
        match decoded.tail_repair {
            JsonlTailRepair::None => {}
            JsonlTailRepair::AppendNewline => {
                let mut file = OpenOptions::new().append(true).open(&path)?;
                file.write_all(b"\n")?;
                file.sync_all()?;
            }
            JsonlTailRepair::TruncateTo(valid_len) => repair_torn_tail(&path, valid_len)?,
        }
        JournalWriter::unopened(&path)?
    };
    SessionStore::from_decoded(
        decoded,
        modified_at,
        Some(Box::new(JsonlJournalBackend::materialized(path, writer))),
    )
}

fn decode_file_from_handle(
    file: &std::fs::File,
) -> Result<pi_session_store::DecodedJsonl, HistoryError> {
    let mut reader = file.try_clone()?;
    reader.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes)?;
    decode_jsonl_bytes(Arc::from(bytes))
}

fn pending_tail_repair(repair: JsonlTailRepair) -> Result<PendingTailRepair, HistoryError> {
    match repair {
        JsonlTailRepair::None => Ok(PendingTailRepair::None),
        JsonlTailRepair::AppendNewline => Ok(PendingTailRepair::AppendNewline),
        JsonlTailRepair::TruncateTo(valid_len) => Ok(PendingTailRepair::TruncateTo(
            u64::try_from(valid_len).map_err(|_| {
                HistoryError::Storage(
                    "session tail repair offset exceeds the platform file size".to_string(),
                )
            })?,
        )),
    }
}

fn repair_torn_tail(path: &Path, valid_len: usize) -> Result<(), HistoryError> {
    let bytes = std::fs::read(path)?;
    let temporary = sibling_temporary_path(path);
    let result = (|| {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(&bytes[..valid_len])?;
        if valid_len > 0 && bytes.get(valid_len.wrapping_sub(1)) != Some(&b'\n') {
            file.write_all(b"\n")?;
        }
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        Ok::<(), HistoryError>(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

pub(crate) fn sibling_temporary_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map_or_else(|| "session".into(), |name| name.to_os_string());
    name.push(".tmp");
    path.with_file_name(name)
}

pub(crate) fn file_modified_at(path: &Path) -> Result<f64, HistoryError> {
    Ok(metadata_modified_at(&std::fs::metadata(path)?))
}

fn metadata_modified_at(metadata: &std::fs::Metadata) -> f64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |duration| duration.as_secs_f64() * 1_000.0)
}

#[cfg(test)]
mod tests {
    use pi_core::{Message, UserMessage};
    use pi_session_store::{
        AgentMessage, BranchQuery, EntryOrder, EntryQuery, ForkPosition, HeaderKind, MAIN_LANE,
        SessionEntry, SessionEntryType,
    };
    use serde_json::Value;

    use super::*;

    fn header() -> SessionHeader {
        let mut header = SessionHeader {
            kind: HeaderKind::Header,
            version: 4,
            id: "session".to_string(),
            created_at: 1,
            parent_session_id: None,
            metadata: None,
            extra: std::collections::BTreeMap::new(),
        };
        header
            .set_wire_field_value("cwd", Some(&"/project"))
            .unwrap();
        header
    }

    fn raw_json(value: Value) -> Arc<RawValue> {
        Arc::from(serde_json::value::to_raw_value(&value).unwrap())
    }

    fn writer_state(store: &SessionStore) -> (bool, usize) {
        store.inspect_backend(|backend| {
            backend
                .and_then(|backend| backend.as_any())
                .and_then(|any| any.downcast_ref::<JsonlJournalBackend>())
                .map_or((false, 0), JsonlJournalBackend::test_writer_state)
        })
    }

    fn set_fail_sync(store: &SessionStore) {
        store.inspect_backend_mut(|backend| {
            backend
                .expect("expected jsonl backend")
                .as_any_mut()
                .expect("expected downcastable backend")
                .downcast_mut::<JsonlJournalBackend>()
                .expect("expected JsonlJournalBackend")
                .test_set_fail_sync();
        });
    }

    #[test]
    fn opened_store_acquires_write_access_lazily_and_clones_share_the_writer() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let created = create_jsonl(&path, header()).unwrap();
        created
            .append_message(Message::User(UserMessage::text("one", 1)))
            .unwrap();
        #[cfg(unix)]
        assert_eq!(writer_state(&created), (true, 0));
        drop(created);

        let opened = open_jsonl_handle(&path).unwrap();
        assert_eq!(writer_state(&opened), (false, 0));
        let shared = opened.clone();
        opened
            .append_message(Message::User(UserMessage::text("two", 2)))
            .unwrap();
        shared
            .append_message(Message::User(UserMessage::text("three", 3)))
            .unwrap();
        #[cfg(unix)]
        assert_eq!(writer_state(&opened), (true, 1));
        assert_eq!(
            opened.load().unwrap().entries,
            read_jsonl(&path).unwrap().entries
        );
        assert_eq!(shared.stats().message_count, 3);
    }

    #[test]
    #[cfg(unix)]
    fn readonly_store_opens_without_a_writer_and_permission_changes_invalidate_it() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let store = create_jsonl(&path, header()).unwrap();
        store
            .append_message(Message::User(UserMessage::text("one", 1)))
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let read_only = open_jsonl_handle(&path).unwrap();
        assert_eq!(writer_state(&read_only), (false, 0));
        assert_eq!(read_only.stats().message_count, 1);
        assert!(
            store
                .append_message(Message::User(UserMessage::text("two", 2)))
                .is_err()
        );
        assert!(!writer_state(&store).0);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn replaced_or_truncated_file_is_not_appended_through_a_cached_writer() {
        for replace in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("session.jsonl");
            let store = create_jsonl(&path, header()).unwrap();
            store
                .append_message(Message::User(UserMessage::text("one", 1)))
                .unwrap();
            let entries = store.load().unwrap().entries;
            let previous = directory.path().join("previous.jsonl");
            if replace {
                std::fs::rename(&path, &previous).unwrap();
                drop(create_jsonl(&path, header()).unwrap());
            } else {
                OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_len(0)
                    .unwrap();
            }
            let before = std::fs::read(&path).unwrap();
            assert!(
                store
                    .append_message(Message::User(UserMessage::text("two", 2)))
                    .is_err()
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert_eq!(store.load().unwrap().entries, entries);
            assert!(!writer_state(&store).0);
            if replace {
                assert_eq!(read_jsonl(&previous).unwrap().entries, entries);
            }
        }
    }

    #[test]
    fn failed_sync_keeps_live_state_unchanged_and_requires_replaying_written_records() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let store = create_jsonl(&path, header()).unwrap();
        store
            .append_message(Message::User(UserMessage::text("one", 1)))
            .unwrap();
        set_fail_sync(&store);
        assert!(
            store
                .append_message(Message::User(UserMessage::text("two", 2)))
                .is_err()
        );
        assert_eq!(store.stats().message_count, 1);
        assert!(!writer_state(&store).0);
        assert!(
            store
                .append_message(Message::User(UserMessage::text("retry", 3)))
                .is_err()
        );

        let recovered = open_jsonl_handle(&path).unwrap();
        assert_eq!(recovered.stats().message_count, 2);
        recovered
            .append_message(Message::User(UserMessage::text("after recovery", 3)))
            .unwrap();
        assert_eq!(read_jsonl(path).unwrap().messages().len(), 3);
    }

    #[test]
    fn fork_reuses_validated_state_without_retaining_the_source_replay_buffer() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("source.jsonl");
        let created = create_jsonl(&path, header()).unwrap();
        let first = created
            .append_message(
                AgentMessage::custom(raw_json(serde_json::json!({
                    "role": "user", "content": [{"type":"text","text":"first"}],
                    "timestamp": 1, "extension": {"keep": [1, 2, 3]}
                })))
                .unwrap(),
            )
            .unwrap();
        created
            .append_message(Message::User(UserMessage::text("last", 2)))
            .unwrap();
        created.set_name(Some("forked name".into())).unwrap();
        created
            .set_label(&first, Some("first label".into()))
            .unwrap();
        created.create_lane("worker", Some(&first)).unwrap();
        drop(created);
        let mut lines = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let mut first_entry: Value = serde_json::from_str(&lines[1]).unwrap();
        first_entry["futureEntryExtension"] = serde_json::json!({"keep": [1, 2, 3]});
        lines[1] = serde_json::to_string(&first_entry).unwrap();
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
        let source = open_jsonl_handle(&path).unwrap();
        for (index, options) in [
            ForkOptions::Tree,
            ForkOptions::Branch {
                entry_id: Some(first.clone()),
                position: Some(ForkPosition::At),
            },
        ]
        .into_iter()
        .enumerate()
        {
            let destination = directory.path().join(format!("fork-{index}.jsonl"));
            let fork = fork_jsonl_to_path(&source, &destination, header(), &options).unwrap();
            let actual = fork.load().unwrap();
            let persisted = read_jsonl(&destination).unwrap();
            let persisted_first: Value = std::fs::read_to_string(&destination)
                .unwrap()
                .lines()
                .nth(1)
                .map(serde_json::from_str)
                .transpose()
                .unwrap()
                .unwrap();
            assert_eq!(
                persisted_first["futureEntryExtension"],
                serde_json::json!({"keep": [1, 2, 3]})
            );
            assert_eq!(actual.entries, persisted.entries);
            assert_eq!(actual.log, persisted.log);
            assert_eq!(actual.labels, persisted.labels);
            assert_eq!(actual.lanes, persisted.lanes);
            assert_eq!(actual.name, persisted.name);
            let original_record = source.get_entry(&first).unwrap();
            let SessionEntry::Message(original) = original_record.entry.as_ref() else {
                panic!()
            };
            let SessionEntry::Message(copied) = actual.entries[0].entry.as_ref() else {
                panic!()
            };
            assert!(!copied.message.shares_replay_source_with(&original.message));
            assert_eq!(
                serde_json::to_value(&copied.message).unwrap(),
                serde_json::to_value(&original.message).unwrap()
            );
            fork.append_message(Message::User(UserMessage::text("continued", 3)))
                .unwrap();
            assert_eq!(
                read_jsonl(&destination).unwrap().entries.len(),
                actual.entries.len() + 1
            );
        }
    }

    #[test]
    fn staged_fork_rolls_back_file_when_dropped_without_commit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("source.jsonl");
        let source = create_jsonl(&path, header()).unwrap();
        let first = source
            .append_message(Message::User(UserMessage::text("first", 1)))
            .unwrap();
        let fork_header = SessionHeader {
            id: "staged-fork".to_string(),
            ..header()
        };
        let (fork, guard) = source
            .fork_staged(
                fork_header,
                &ForkOptions::Branch {
                    entry_id: Some(first),
                    position: Some(ForkPosition::At),
                },
            )
            .unwrap();
        let fork_path = fork.session_file().unwrap().to_path_buf();
        assert!(fork_path.exists());
        drop(guard);
        assert!(!fork_path.exists());
    }

    #[test]
    fn reads_old_parent_paths_as_unknown_header_fields() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        for parent_session_id in [None, Some("parent-id".to_string())] {
            let mut expected = header();
            expected.parent_session_id = parent_session_id;
            let mut saved = serde_json::to_value(&expected).unwrap();
            saved["legacyParentSessionPath"] = serde_json::json!("/old/parent.jsonl");
            std::fs::write(&path, format!("{saved}\n")).unwrap();

            let (store, document) = open_jsonl(&path).unwrap();

            assert_eq!(store.header().parent_session_id, expected.parent_session_id);
            assert_eq!(
                document.header.parent_session_id,
                expected.parent_session_id
            );
            assert_eq!(
                document
                    .header
                    .wire_field_as::<String>("legacyParentSessionPath")
                    .unwrap()
                    .as_deref(),
                Some("/old/parent.jsonl")
            );
        }
    }

    #[test]
    fn deferred_log_materializes_all_staged_mutations_once() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested/session.jsonl");
        let log = create_deferred_jsonl(&path, header()).unwrap();
        let id = log
            .append_message(Message::User(UserMessage::text("hello", 1)))
            .unwrap();
        log.set_label(&id, Some("first".to_string())).unwrap();

        assert!(!path.exists());
        assert!(!log.is_materialized());
        assert_eq!(log.load().unwrap().messages().len(), 1);

        assert!(log.materialize().unwrap());
        assert!(path.exists());
        assert!(log.is_materialized());
        assert!(!log.materialize().unwrap());
        log.append_message(Message::User(UserMessage::text("after", 2)))
            .unwrap();

        let (_, reopened) = open_jsonl(&path).unwrap();
        assert_eq!(reopened.messages().len(), 2);
        assert_eq!(reopened.labels.get(&id).map(String::as_str), Some("first"));
    }

    #[test]
    fn deferred_materialization_never_overwrites_a_racing_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let log = create_deferred_jsonl(&path, header()).unwrap();
        log.append_message(Message::User(UserMessage::text("staged", 1)))
            .unwrap();
        std::fs::write(&path, "sentinel\n").unwrap();

        assert!(log.materialize().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "sentinel\n");
        assert!(!log.is_materialized());
        assert_eq!(log.load().unwrap().messages().len(), 1);
    }

    #[test]
    fn deferred_log_cannot_be_forked_before_it_is_saved() {
        let directory = tempfile::tempdir().unwrap();
        let log = create_deferred_jsonl(directory.path().join("source.jsonl"), header()).unwrap();
        let error = match log.fork(
            SessionHeader {
                id: "fork".to_string(),
                ..header()
            },
            &ForkOptions::default(),
        ) {
            Ok(_) => panic!("expected an unsaved session to reject forking"),
            Err(error) => error,
        };

        assert!(error.to_string().contains("first assistant response"));
    }

    #[test]
    fn writes_exact_v4_shape_and_replays_shared_sequence() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let log = create_jsonl(&path, header()).unwrap();
        let id = log
            .append_message(Message::User(UserMessage::text("hello", 1)))
            .unwrap();
        log.set_label(&id, Some("first".to_string())).unwrap();

        let lines = std::fs::read_to_string(&path).unwrap();
        let values = lines
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(values[0]["kind"], "header");
        assert_eq!(values[0]["version"], 4);
        assert_eq!(values[1]["kind"], "entry");
        assert_eq!(values[1]["seq"], 1);
        assert_eq!(values[1]["type"], "message");
        assert_eq!(values[1]["message"]["timestamp"], 1);
        assert_eq!(values[2]["kind"], "fact");
        assert_eq!(values[2]["seq"], 2);

        let (_, document) = open_jsonl(&path).unwrap();
        assert_eq!(document.stats.message_count, 1);
        assert_eq!(document.labels.get(&id).map(String::as_str), Some("first"));
    }

    #[test]
    fn repairs_only_a_syntactically_torn_final_append() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let log = create_jsonl(&path, header()).unwrap();
        log.append_message(Message::User(UserMessage::text("before", 1)))
            .unwrap();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"kind\":\"entry\"")
            .unwrap();

        let (reopened, document) = open_jsonl(&path).unwrap();
        assert_eq!(document.messages().len(), 1);
        reopened
            .append_message(Message::User(UserMessage::text("after", 2)))
            .unwrap();
        assert_eq!(reopened.load().unwrap().messages().len(), 2);
    }

    #[test]
    fn read_ignores_a_torn_tail_without_repairing_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let log = create_jsonl(&path, header()).unwrap();
        log.append_message(Message::User(UserMessage::text("before", 1)))
            .unwrap();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"kind\":\"entry\"")
            .unwrap();
        let before = std::fs::read(&path).unwrap();

        let document = read_jsonl(&path).unwrap();

        assert_eq!(document.messages().len(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn preserves_agent_message_wire_extensions_across_jsonl_replay() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let log = create_jsonl(&path, header()).unwrap();
        let wire = serde_json::json!({
            "role": "user",
            "content": [{
                "type": "text",
                "text": "compact input",
                "futureNested": {"keep": true}
            }],
            "timestamp": 9,
            "futureField": {"keep": true}
        });
        log.append_message(AgentMessage::custom(raw_json(wire.clone())).unwrap())
            .unwrap();

        let (_, document) = open_jsonl(&path).unwrap();
        assert_eq!(serde_json::to_value(&document.messages()[0]).unwrap(), wire);
    }

    #[test]
    fn parallel_replay_preserves_order_and_torn_tail_repair() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("large-session.jsonl");
        let log = create_jsonl(&path, header()).unwrap();
        let payload = "x".repeat(512);
        log.append_batch((0..2_048).map(|index| {
            SessionEntry::message(
                AgentMessage::from_message(Message::User(UserMessage::text(
                    format!("{index}:{payload}"),
                    index,
                )))
                .unwrap(),
            )
        }))
        .unwrap();
        drop(log);
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(br#"{"kind":"entry"#)
            .unwrap();

        let reopened = open_jsonl_handle(&path).unwrap();
        let entries = reopened.branch_entries().unwrap();
        assert_eq!(entries.len(), 2_048);
        assert!(std::fs::read(&path).unwrap().ends_with(b"\n"));
    }

    #[test]
    fn queries_and_persisted_lane_moves_follow_v4_rules() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let log = create_jsonl(&path, header()).unwrap();
        let first = log
            .append_message(Message::User(UserMessage::text("first", 1)))
            .unwrap();
        log.append_message(Message::User(UserMessage::text("abandoned", 2)))
            .unwrap();
        log.move_lane(MAIN_LANE, Some(&first)).unwrap();
        log.append_message(Message::User(UserMessage::text("replacement", 3)))
            .unwrap();

        let branch = log
            .find_entries_on_branch(&BranchQuery {
                entries: EntryQuery {
                    entry_type: Some(SessionEntryType::Message),
                    order: EntryOrder::OldestFirst,
                    ..EntryQuery::default()
                },
                ..BranchQuery::default()
            })
            .unwrap();
        assert_eq!(branch.len(), 2);
        let (_, reopened) = open_jsonl(&path).unwrap();
        assert_eq!(reopened.context().unwrap().messages.len(), 2);
    }
}
