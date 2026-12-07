use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use pi_core::Message;
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};

use super::backend::{JsonlJournalBackend, SessionJournalBackend};
use super::state::SessionState;
use super::validation::{
    validate_mutation_payload, validate_new_lane_record, validate_provisioned_entry,
};
use super::writer::{JournalWriter, PendingTailRepair};
use crate::history::{
    AgentMessage, BranchQuery, EntryQuery, ForkOptions, HistoryError, JsonlSessionMetadata,
    LanePointer, LaneRecord, LaneRecordEntry, LogItem, MAIN_LANE, MessageEntry, NewLaneRecord,
    ProvisionedEntry, RecordQuery, SESSION_SCHEMA_VERSION, SessionContext,
    SessionContextBuildOptions, SessionDocument, SessionEntry, SessionFact, SessionHeader,
    SessionMutation, SessionRecord, SessionStats, SharedLaneRecord, SharedSessionEntry,
    SharedSessionRecord, build_session_context, next_unique_id, now_ms,
};

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const PARALLEL_REPLAY_MIN_BYTES: usize = 1_048_576;
const PARALLEL_REPLAY_MIN_MUTATIONS: usize = 2_048;
const PARALLEL_REPLAY_MAX_WORKERS: usize = 8;

/// Fallible conversion accepted by journal message append APIs.
pub trait IntoJournalMessage {
    fn into_journal_message(self) -> Result<AgentMessage, HistoryError>;
}

impl IntoJournalMessage for AgentMessage {
    fn into_journal_message(self) -> Result<AgentMessage, HistoryError> {
        Ok(self)
    }
}

impl IntoJournalMessage for Message {
    fn into_journal_message(self) -> Result<AgentMessage, HistoryError> {
        AgentMessage::from_message(self).map_err(HistoryError::from)
    }
}

/// Shared owner of one session's history and its validated, durable mutations.
/// Clones continue the same history and mutation sequence.
#[derive(Clone)]
pub struct SessionStore {
    inner: Arc<SessionStoreInner>,
}

impl std::fmt::Debug for SessionStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionStore")
            .field("path", &self.inner.path)
            .field("session_id", &self.inner.header.id)
            .field("materialized", &self.is_materialized())
            .finish()
    }
}

struct SessionStoreInner {
    path: PathBuf,
    header: SessionHeader,
    metadata: JsonlSessionMetadata,
    state: Mutex<SessionState>,
    backend: Mutex<Option<Box<dyn SessionJournalBackend>>>,
}

impl SessionStore {
    /// Creates a pure ephemeral session log with no persistence backend or filesystem path.
    pub fn ephemeral(header: SessionHeader) -> Result<Self, HistoryError> {
        validate_header(&header)?;
        let modified_at = header.created_at as f64;
        Ok(Self::from_parts(
            PathBuf::new(),
            header,
            SessionState::default(),
            modified_at,
            None,
        ))
    }

    /// Creates a session log backed by a caller-supplied [`SessionJournalBackend`].
    pub fn with_backend(
        header: SessionHeader,
        backend: Box<dyn SessionJournalBackend>,
    ) -> Result<Self, HistoryError> {
        validate_header(&header)?;
        let path = backend
            .filesystem_path()
            .map_or_else(PathBuf::new, Path::to_path_buf);
        let modified_at = backend
            .modified_at_ms()?
            .unwrap_or(header.created_at as f64);
        Ok(Self::from_parts(
            path,
            header,
            SessionState::default(),
            modified_at,
            Some(backend),
        ))
    }

    /// Non-persistent store that retains a logical route path (e.g. CLI `--no-session`).
    pub(crate) fn ephemeral_at(
        path: impl Into<PathBuf>,
        header: SessionHeader,
    ) -> Result<Self, HistoryError> {
        validate_header(&header)?;
        let modified_at = header.created_at as f64;
        Ok(Self::from_parts(
            path.into(),
            header,
            SessionState::default(),
            modified_at,
            None,
        ))
    }

    pub fn create(path: impl Into<PathBuf>, header: SessionHeader) -> Result<Self, HistoryError> {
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
        let modified_at = file_modified_at(&path)?;
        let writer = JournalWriter::created(file)?;
        Ok(Self::from_parts(
            path.clone(),
            header,
            SessionState::default(),
            modified_at,
            Some(Box::new(JsonlJournalBackend::materialized(path, writer))),
        ))
    }

    /// Creates an in-memory session log whose JSONL file is written only when
    /// [`SessionStore::materialize`] is called.
    pub fn create_deferred(
        path: impl Into<PathBuf>,
        header: SessionHeader,
    ) -> Result<Self, HistoryError> {
        validate_header(&header)?;
        let path = path.into();
        let backend = JsonlJournalBackend::deferred(path.clone())?;
        let modified_at = header.created_at as f64;
        Ok(Self::from_parts(
            path,
            header,
            SessionState::default(),
            modified_at,
            Some(Box::new(backend)),
        ))
    }

    pub fn open(path: impl Into<PathBuf>) -> Result<(Self, SessionDocument), HistoryError> {
        let log = Self::open_handle(path)?;
        let document = log.load()?;
        Ok((log, document))
    }

    /// Opens and fully validates a persisted journal without cloning an
    /// immediate [`SessionDocument`] snapshot. Frontends that need session
    /// metadata before constructing the runtime can retain this handle and
    /// hand it to the session manager, avoiding a second JSONL replay.
    pub fn open_handle(path: impl Into<PathBuf>) -> Result<Self, HistoryError> {
        Self::open_handle_with_tail_policy(path.into(), false)
    }

    /// Validates the exact create-only staging handle and transfers that same
    /// filesystem object into the shared writer without reopening its path.
    pub(crate) fn open_created_handle_preserving_bytes(
        path: impl Into<PathBuf>,
        file: std::fs::File,
        expected_identity: &same_file::Handle,
    ) -> Result<Self, HistoryError> {
        let path = path.into();
        let file_identity = same_file::Handle::from_file(file.try_clone()?)?;
        if file_identity != *expected_identity
            || same_file::Handle::from_path(&path)? != *expected_identity
        {
            return Err(HistoryError::Storage(
                "staged session destination changed before validation".to_string(),
            ));
        }
        let (header, state, repair) = load_file_from_handle(&file)?;
        if same_file::Handle::from_path(&path)? != *expected_identity {
            return Err(HistoryError::Storage(
                "staged session destination changed during validation".to_string(),
            ));
        }
        let pending = match repair {
            TailRepair::None => PendingTailRepair::None,
            TailRepair::AppendNewline => PendingTailRepair::AppendNewline,
            TailRepair::TruncateTo(valid_len) => {
                PendingTailRepair::TruncateTo(u64::try_from(valid_len).map_err(|_| {
                    HistoryError::Storage(
                        "session tail repair offset exceeds the platform file size".to_string(),
                    )
                })?)
            }
        };
        let modified_at = metadata_modified_at(&file.metadata()?);
        let writer =
            JournalWriter::created_with_identity_and_tail_repair(file, expected_identity, pending)?;
        writer.validate_staged_identity(&path, expected_identity)?;
        Ok(Self::from_parts(
            path.clone(),
            header,
            state,
            modified_at,
            Some(Box::new(JsonlJournalBackend::materialized(path, writer))),
        ))
    }

    fn open_handle_with_tail_policy(
        path: PathBuf,
        defer_tail_repair: bool,
    ) -> Result<Self, HistoryError> {
        let (header, state, repair) = load_file(&path)?;
        let modified_at = file_modified_at(&path)?;
        let writer = if defer_tail_repair {
            let pending = match repair {
                TailRepair::None => PendingTailRepair::None,
                TailRepair::AppendNewline => PendingTailRepair::AppendNewline,
                TailRepair::TruncateTo(valid_len) => {
                    PendingTailRepair::TruncateTo(u64::try_from(valid_len).map_err(|_| {
                        HistoryError::Storage(
                            "session tail repair offset exceeds the platform file size".to_string(),
                        )
                    })?)
                }
            };
            JournalWriter::unopened_with_tail_repair(&path, pending)?
        } else {
            match repair {
                TailRepair::None => {}
                TailRepair::AppendNewline => {
                    let mut file = OpenOptions::new().append(true).open(&path)?;
                    file.write_all(b"\n")?;
                    file.sync_all()?;
                }
                TailRepair::TruncateTo(valid_len) => repair_torn_tail(&path, valid_len)?,
            }
            JournalWriter::unopened(&path)?
        };
        Ok(Self::from_parts(
            path.clone(),
            header,
            state,
            modified_at,
            Some(Box::new(JsonlJournalBackend::materialized(path, writer))),
        ))
    }

    /// Reads a coherent v4 document without modifying the source file.
    ///
    /// A syntactically torn final append is ignored in the returned snapshot,
    /// but unlike [`SessionStore::open`] this method never appends a newline or
    /// truncates the source. This makes it safe for derived-index scans that
    /// may observe a session while another process is appending to it.
    pub fn read(path: impl AsRef<Path>) -> Result<SessionDocument, HistoryError> {
        let (header, state, _repair) = load_file(path.as_ref())?;
        Ok(state.document(header))
    }

    /// Reads history for display without preparing a runtime or modifying the file.
    /// See [`crate::SessionTranscript`] for the projection's scope.
    pub fn read_transcript(
        path: impl AsRef<Path>,
    ) -> Result<crate::SessionTranscript, HistoryError> {
        let (header, state, _repair) = load_file_for(path.as_ref(), ReadMode::Transcript)?;
        state.into_transcript(header)
    }

    fn from_parts(
        path: PathBuf,
        header: SessionHeader,
        state: SessionState,
        modified_at: f64,
        backend: Option<Box<dyn SessionJournalBackend>>,
    ) -> Self {
        let metadata = JsonlSessionMetadata {
            id: header.id.clone(),
            created_at: header.created_at,
            cwd: header.wire_field_as::<PathBuf>("cwd").ok().flatten(),
            path: path.clone(),
            modified_at,
            source_format: SESSION_SCHEMA_VERSION,
            parent_session_id: header.parent_session_id.clone(),
            metadata: header.metadata.clone(),
        };
        Self {
            inner: Arc::new(SessionStoreInner {
                path,
                header,
                metadata,
                state: Mutex::new(state),
                backend: Mutex::new(backend),
            }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Returns the materialized local file path when backed by a filesystem journal.
    pub fn materialized_file_path(&self) -> Option<PathBuf> {
        let backend = self
            .inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let backend = backend.as_ref()?;
        backend
            .is_materialized()
            .then(|| backend.filesystem_path().map(Path::to_path_buf))
            .flatten()
    }

    /// Permanently retires the shared writer before an unpublished staged
    /// file is removed. Every clone shares this terminal state, so rollback
    /// both releases open descriptors and prevents a retained clone from
    /// reopening the discarded pathname.
    pub(crate) fn close_writer_for_staged_rollback(&self) {
        let mut backend = self
            .inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(backend) = backend.as_mut() {
            backend.retire_for_rollback();
        }
    }

    pub(crate) fn validate_staged_identity(
        &self,
        expected_identity: &same_file::Handle,
    ) -> Result<(), HistoryError> {
        let backend = self
            .inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(backend) = backend.as_ref() else {
            return Err(HistoryError::Storage(
                "staged session writer is not materialized".to_string(),
            ));
        };
        backend.validate_staged_identity(expected_identity)
    }

    pub fn id(&self) -> &str {
        &self.inner.header.id
    }

    pub fn header(&self) -> SessionHeader {
        self.inner.header.clone()
    }

    pub fn metadata(&self) -> Result<JsonlSessionMetadata, HistoryError> {
        let mut metadata = self.inner.metadata.clone();
        let backend = self
            .inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(backend) = backend.as_ref()
            && let Some(modified_at) = backend.modified_at_ms()?
        {
            metadata.modified_at = modified_at;
        }
        Ok(metadata)
    }

    pub fn is_materialized(&self) -> bool {
        self.inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|backend| backend.is_materialized())
    }

    /// Whether this log has an attached persistence backend (such as [`JsonlJournalBackend`]
    /// or a custom database backend). Pure ephemeral sessions return `false`.
    pub fn is_persistent(&self) -> bool {
        self.inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Materializes deferred state into the attached [`SessionJournalBackend`], if any.
    /// Returns `true` when this call newly materialized external storage.
    pub fn materialize(&self) -> Result<bool, HistoryError> {
        let mut backend = self
            .inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match backend.as_mut() {
            Some(backend) => backend.materialize(&self.inner.header),
            None => Ok(false),
        }
    }

    pub fn load(&self) -> Result<SessionDocument, HistoryError> {
        Ok(self.state().document(self.header()))
    }

    /// Returns a revision-stable immutable document shared by all readers.
    /// The first read after a mutation refreshes an unretained cached document
    /// incrementally, or materializes a new document if readers still hold the
    /// previous view. Reads at the same revision clone only the [`Arc`].
    pub fn shared_document(&self) -> Result<Arc<SessionDocument>, HistoryError> {
        Ok(self.state().shared_document(self.header()))
    }

    pub fn main_branch_snapshot(&self) -> Result<Vec<SessionMutation>, HistoryError> {
        self.state().create_main_branch_snapshot_mutations()
    }

    pub(crate) fn sequence(&self) -> u64 {
        self.state().sequence()
    }

    pub fn leaf_id(&self) -> Option<String> {
        self.leaf_id_for_lane(MAIN_LANE).ok().flatten()
    }

    pub fn leaf_id_for_lane(&self, lane: &str) -> Result<Option<String>, HistoryError> {
        self.state().require_lane(lane)
    }

    pub fn get_entry(&self, id: &str) -> Option<SharedSessionRecord> {
        self.state().get_entry(id)
    }

    pub fn lanes(&self) -> Vec<LanePointer> {
        self.state().lanes()
    }

    pub fn create_lane(
        &self,
        lane: impl Into<String>,
        at: Option<&str>,
    ) -> Result<(), HistoryError> {
        let lane = lane.into();
        let mut state = self.state();
        state.validate_new_lane(&lane)?;
        state.validate_target(at)?;
        let mutation = SessionMutation::Lane {
            seq: state.next_sequence(),
            lane,
            leaf_id: at.map(str::to_string),
        };
        self.commit(&mut state, mutation)
    }

    pub fn move_lane(&self, lane: &str, to: Option<&str>) -> Result<(), HistoryError> {
        let mut state = self.state();
        state.require_lane(lane)?;
        state.validate_target(to)?;
        let mutation = SessionMutation::Lane {
            seq: state.next_sequence(),
            lane: lane.to_string(),
            leaf_id: to.map(str::to_string),
        };
        self.commit(&mut state, mutation)
    }

    /// Compatibility spelling for moving the main lane.
    pub fn branch(&self, leaf_id: Option<&str>) -> Result<(), HistoryError> {
        self.move_lane(MAIN_LANE, leaf_id)
    }

    pub fn append_entry(
        &self,
        provisioned: ProvisionedEntry,
        lane: &str,
    ) -> Result<SharedSessionRecord, HistoryError> {
        validate_provisioned_entry(&provisioned)?;
        let mut state = self.state();
        let parent_id = state.require_lane(lane)?;
        state.validate_unused_id(&provisioned.id)?;
        let timestamp_ms = now_ms();
        let record = Arc::new(SessionRecord {
            id: provisioned.id,
            seq: state.next_sequence(),
            parent_id,
            timestamp_ms,
            entry: normalize_entry_for_commit(&provisioned.entry, timestamp_ms)?,
            raw: None,
        });
        let mutation = SessionMutation::Entry {
            lane: Some(lane.to_string()),
            record: Arc::clone(&record),
        };
        self.commit(&mut state, mutation)?;
        Ok(record)
    }

    pub fn append_to_lane(&self, entry: SessionEntry, lane: &str) -> Result<String, HistoryError> {
        Ok(self.append_session_record_to_lane(entry, lane)?.id.clone())
    }

    /// Appends an entry and returns the authoritative tree record that was
    /// committed. Frontend wire adapters use this to preserve Pi entry IDs,
    /// parents, and timestamps without re-reading mutable session state.
    pub fn append_session_record_to_lane(
        &self,
        entry: SessionEntry,
        lane: &str,
    ) -> Result<SharedSessionRecord, HistoryError> {
        self.append_shared_session_record_to_lane(Arc::new(entry), lane)
    }

    pub(crate) fn append_shared_session_record_to_lane(
        &self,
        entry: SharedSessionEntry,
        lane: &str,
    ) -> Result<SharedSessionRecord, HistoryError> {
        self.append_entry(
            ProvisionedEntry {
                id: next_unique_id("entry"),
                entry,
            },
            lane,
        )
    }

    pub fn append(&self, entry: SessionEntry) -> Result<String, HistoryError> {
        self.append_to_lane(entry, MAIN_LANE)
    }

    pub fn append_session_record(
        &self,
        entry: SessionEntry,
    ) -> Result<SharedSessionRecord, HistoryError> {
        self.append_session_record_to_lane(entry, MAIN_LANE)
    }

    pub(crate) fn append_shared_session_record(
        &self,
        entry: SharedSessionEntry,
    ) -> Result<SharedSessionRecord, HistoryError> {
        self.append_shared_session_record_to_lane(entry, MAIN_LANE)
    }

    pub fn append_message(&self, message: impl IntoJournalMessage) -> Result<String, HistoryError> {
        self.append(SessionEntry::message(message.into_journal_message()?))
    }

    pub fn append_custom_entry(
        &self,
        custom_type: impl Into<String>,
        data: Option<Arc<RawValue>>,
    ) -> Result<String, HistoryError> {
        self.append(SessionEntry::Custom(crate::history::CustomEntry {
            custom_type: custom_type.into(),
            data,
        }))
    }

    pub fn append_batch(
        &self,
        entries: impl IntoIterator<Item = SessionEntry>,
    ) -> Result<Vec<String>, HistoryError> {
        self.append_batch_records(entries).map(|records| {
            records
                .into_iter()
                .map(|record| record.id.clone())
                .collect()
        })
    }

    pub fn append_batch_records(
        &self,
        entries: impl IntoIterator<Item = SessionEntry>,
    ) -> Result<Vec<SharedSessionRecord>, HistoryError> {
        self.append_shared_batch_records(entries.into_iter().map(Arc::new))
    }

    pub(crate) fn append_shared_batch_records(
        &self,
        entries: impl IntoIterator<Item = SharedSessionEntry>,
    ) -> Result<Vec<SharedSessionRecord>, HistoryError> {
        self.append_shared_batch_records_with(entries, now_ms, || {})
    }

    fn append_shared_batch_records_with(
        &self,
        entries: impl IntoIterator<Item = SharedSessionEntry>,
        timestamp_ms: impl FnMut() -> i64,
        before_state_lock: impl FnOnce(),
    ) -> Result<Vec<SharedSessionRecord>, HistoryError> {
        let entries = entries
            .into_iter()
            .map(|entry| (entry, None))
            .collect::<Vec<_>>();
        before_state_lock();
        self.append_prepared_batch_records(entries, false, timestamp_ms)
    }

    pub(crate) fn append_normalized_batch_records(
        &self,
        entries: impl IntoIterator<Item = (SharedSessionEntry, i64)>,
    ) -> Result<Vec<SharedSessionRecord>, HistoryError> {
        self.append_prepared_batch_records(
            entries
                .into_iter()
                .map(|(entry, timestamp_ms)| (entry, Some(timestamp_ms))),
            true,
            now_ms,
        )
    }

    fn append_prepared_batch_records(
        &self,
        entries: impl IntoIterator<Item = (SharedSessionEntry, Option<i64>)>,
        already_normalized: bool,
        mut timestamp_ms: impl FnMut() -> i64,
    ) -> Result<Vec<SharedSessionRecord>, HistoryError> {
        let mut state = self.state();
        let mut mutations = Vec::new();
        let mut records = Vec::new();
        let mut parent_id = state.require_lane(MAIN_LANE)?;
        let mut next_sequence = state.next_sequence();
        for (entry, prepared_timestamp_ms) in entries {
            let timestamp_ms = prepared_timestamp_ms.unwrap_or_else(&mut timestamp_ms);
            let id = next_unique_id("entry");
            validate_provisioned_entry(&ProvisionedEntry {
                id: id.clone(),
                entry: Arc::clone(&entry),
            })?;
            let entry = if already_normalized {
                entry
            } else {
                normalize_entry_for_commit(&entry, timestamp_ms)?
            };
            let record = Arc::new(SessionRecord {
                id: id.clone(),
                seq: next_sequence,
                parent_id,
                timestamp_ms,
                entry,
                raw: None,
            });
            let mutation = SessionMutation::Entry {
                lane: Some(MAIN_LANE.to_string()),
                record: Arc::clone(&record),
            };
            mutations.push(mutation);
            parent_id = Some(id.clone());
            next_sequence = next_sequence.saturating_add(1);
            records.push(record);
        }
        self.commit_mutations(&mut state, mutations)?;
        Ok(records)
    }

    pub fn append_record(
        &self,
        new_record: NewLaneRecord,
    ) -> Result<SharedLaneRecord, HistoryError> {
        let mut records = self.append_records_batch([new_record])?;
        Ok(records.pop().expect("one requested lane record"))
    }

    /// Commits one runtime operation's records before publishing its live state.
    pub(crate) fn append_records_batch(
        &self,
        new_records: impl IntoIterator<Item = NewLaneRecord>,
    ) -> Result<Vec<SharedLaneRecord>, HistoryError> {
        let mut state = self.state();
        let mut open_operations = std::collections::HashMap::<String, Vec<String>>::new();
        let mut record_ids = std::collections::HashSet::new();
        let mut records = Vec::new();
        let mut mutations = Vec::new();
        let mut next_sequence = state.next_sequence();
        for new_record in new_records {
            validate_new_lane_record(&new_record)?;
            state.require_lane(&new_record.lane)?;
            state.validate_unused_id(&new_record.id)?;
            if !record_ids.insert(new_record.id.clone()) {
                return Err(HistoryError::AlreadyExists(new_record.id));
            }
            if matches!(
                new_record.record.as_ref(),
                LaneRecordEntry::OperationStarted { .. }
                    | LaneRecordEntry::OperationFinished { .. }
            ) {
                let open = match open_operations.entry(new_record.lane.clone()) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => entry.insert(
                        state
                            .find_open_operations(&new_record.lane, None)?
                            .into_iter()
                            .map(|record| record.id.clone())
                            .collect(),
                    ),
                };
                match new_record.record.as_ref() {
                    LaneRecordEntry::OperationStarted { .. } => {
                        if let Some(id) = open.first() {
                            return Err(HistoryError::Storage(format!(
                                "lane {} already has an open operation {}",
                                new_record.lane, id
                            )));
                        }
                        open.push(new_record.id.clone());
                    }
                    LaneRecordEntry::OperationFinished { run_id, .. } => {
                        open.retain(|id| id != run_id);
                    }
                    _ => unreachable!(),
                }
            }
            let record = Arc::new(LaneRecord {
                id: new_record.id,
                seq: next_sequence,
                lane: new_record.lane,
                timestamp_ms: now_ms(),
                record: new_record.record,
            });
            next_sequence = next_sequence.saturating_add(1);
            mutations.push(SessionMutation::Record {
                record: Arc::clone(&record),
            });
            records.push(record);
        }
        self.commit_mutations(&mut state, mutations)?;
        Ok(records)
    }

    pub fn find_entries(
        &self,
        query: &EntryQuery,
    ) -> Result<Vec<SharedSessionRecord>, HistoryError> {
        self.state().find_entries(query)
    }

    pub fn find_entries_on_branch(
        &self,
        query: &BranchQuery,
    ) -> Result<Vec<SharedSessionRecord>, HistoryError> {
        self.find_entries_on_lane_branch(MAIN_LANE, query)
    }

    pub fn find_entries_on_lane_branch(
        &self,
        lane: &str,
        query: &BranchQuery,
    ) -> Result<Vec<SharedSessionRecord>, HistoryError> {
        self.state().find_entries_on_branch(query, lane)
    }

    /// Reads the active main branch directly from the journal's structural
    /// index without materializing records, facts, or the full mutation log.
    pub fn branch_entries(&self) -> Result<Vec<SharedSessionRecord>, HistoryError> {
        self.state().branch_entries_for_lane(MAIN_LANE)
    }

    pub fn branch_entries_at(
        &self,
        leaf_id: Option<&str>,
    ) -> Result<Vec<SharedSessionRecord>, HistoryError> {
        self.state().branch_entries_at(leaf_id)
    }

    pub fn context(&self) -> Result<SessionContext, HistoryError> {
        self.context_with_options(&SessionContextBuildOptions::default())
    }

    pub fn context_with_options(
        &self,
        options: &SessionContextBuildOptions,
    ) -> Result<SessionContext, HistoryError> {
        if options.entry_transforms.is_empty() && options.entry_projectors.is_empty() {
            return self
                .inner
                .header
                .with_initial_tools(self.state().default_context_for_lane(MAIN_LANE)?);
        }
        let entries = self.branch_entries()?;
        self.inner
            .header
            .with_initial_tools(build_session_context(&entries, options)?)
    }

    pub fn context_at_with_options(
        &self,
        leaf_id: Option<&str>,
        options: &SessionContextBuildOptions,
    ) -> Result<SessionContext, HistoryError> {
        if options.entry_transforms.is_empty() && options.entry_projectors.is_empty() {
            return self
                .inner
                .header
                .with_initial_tools(self.state().default_context_at(leaf_id)?);
        }
        let entries = self.branch_entries_at(leaf_id)?;
        self.inner
            .header
            .with_initial_tools(build_session_context(&entries, options)?)
    }

    /// The last branch mutation overrides the session's initial selection.
    /// Older journals keep deriving their initial selection from tree entries.
    pub(crate) fn selected_active_tools(&self) -> Result<Option<Vec<String>>, HistoryError> {
        let latest = self.find_entries_on_branch(&crate::BranchQuery {
            entries: crate::EntryQuery {
                entry_type: Some(crate::SessionEntryType::ActiveToolsChange),
                limit: Some(1),
                ..Default::default()
            },
            ..Default::default()
        })?;
        if let Some(record) = latest.into_iter().next()
            && let SessionEntry::ActiveToolsChange(change) = record.entry.as_ref()
        {
            return Ok(Some(change.active_tool_names.clone()));
        }
        self.inner.header.initial_active_tools()
    }

    pub fn find_records(&self, query: &RecordQuery) -> Result<Vec<SharedLaneRecord>, HistoryError> {
        self.state().find_records(query)
    }

    pub fn find_open_operations(
        &self,
        lane: &str,
        limit: Option<usize>,
    ) -> Result<Vec<SharedLaneRecord>, HistoryError> {
        self.state().find_open_operations(lane, limit)
    }

    pub fn get_log(
        &self,
        after_seq: Option<u64>,
        limit: Option<usize>,
    ) -> Result<Vec<LogItem>, HistoryError> {
        self.state().get_log(after_seq, limit)
    }

    pub fn name(&self) -> Option<String> {
        self.state().name()
    }

    pub fn set_name(&self, name: Option<String>) -> Result<(), HistoryError> {
        let mut state = self.state();
        let mutation = SessionMutation::Fact {
            seq: state.next_sequence(),
            fact: SessionFact::Name { name },
        };
        self.commit(&mut state, mutation)
    }

    /// Commits a metadata fact together with a real tree entry for external session consumers.
    pub(crate) fn set_name_with_entry(
        &self,
        name: Option<String>,
    ) -> Result<SharedSessionRecord, HistoryError> {
        self.append_metadata_fact(SessionFact::Name { name }, "session_info")
    }

    pub(crate) fn set_label_with_entry(
        &self,
        target_id: &str,
        label: Option<String>,
    ) -> Result<SharedSessionRecord, HistoryError> {
        self.append_metadata_fact(
            SessionFact::Label {
                target_id: target_id.to_string(),
                label: label.filter(|label| !label.is_empty()),
            },
            "label",
        )
    }

    fn append_metadata_fact(
        &self,
        fact: SessionFact,
        kind: &str,
    ) -> Result<SharedSessionRecord, HistoryError> {
        let mut state = self.state();
        let mut data = serde_json::Map::new();
        data.insert("type".into(), Value::String(kind.to_string()));
        match &fact {
            SessionFact::Name { name } => {
                if let Some(name) = name {
                    data.insert("name".into(), Value::String(name.clone()));
                }
            }
            SessionFact::Label { target_id, label } => {
                state.validate_target(Some(target_id))?;
                data.insert("targetId".into(), Value::String(target_id.clone()));
                if let Some(label) = label {
                    data.insert("label".into(), Value::String(label.clone()));
                }
            }
        }
        let record = Arc::new(SessionRecord {
            id: next_unique_id("entry"),
            seq: state.next_sequence(),
            parent_id: state.require_lane(MAIN_LANE)?,
            timestamp_ms: now_ms(),
            entry: Arc::new(SessionEntry::Custom(crate::history::CustomEntry {
                custom_type: format!("pi.coding-agent.legacy.{kind}"),
                data: Some(
                    crate::raw_json::document(&Value::Object(data))
                        .map_err(HistoryError::InvalidPayload)?,
                ),
            })),
            raw: None,
        });
        self.commit_mutations(
            &mut state,
            vec![
                SessionMutation::Entry {
                    lane: Some(MAIN_LANE.to_string()),
                    record: Arc::clone(&record),
                },
                SessionMutation::Fact {
                    seq: record.seq.saturating_add(1),
                    fact,
                },
            ],
        )?;
        Ok(record)
    }

    pub fn label(&self, target_id: &str) -> Option<String> {
        self.state().label(target_id)
    }

    pub fn set_label(&self, target_id: &str, label: Option<String>) -> Result<(), HistoryError> {
        let mut state = self.state();
        state.validate_target(Some(target_id))?;
        let mutation = SessionMutation::Fact {
            seq: state.next_sequence(),
            fact: SessionFact::Label {
                target_id: target_id.to_string(),
                label,
            },
        };
        self.commit(&mut state, mutation)
    }

    pub fn stats(&self) -> SessionStats {
        self.state().stats()
    }

    pub fn fork(
        &self,
        path: impl Into<PathBuf>,
        mut header: SessionHeader,
        options: &ForkOptions,
    ) -> Result<Self, HistoryError> {
        if let Some(tools) = self.inner.header.initial_active_tools()? {
            header.set_initial_active_tools(tools)?;
        }
        validate_header(&header)?;
        let path = path.into();
        let mut mutations = self.state().create_fork_mutations(options)?;
        for mutation in &mut mutations {
            let SessionMutation::Entry { record, .. } = mutation else {
                continue;
            };
            let SessionEntry::Message(entry) = record.entry.as_ref() else {
                continue;
            };
            let message = entry
                .message
                .compact_replay_source()
                .map_err(HistoryError::from)?;
            if entry.message.ptr_eq(&message) {
                continue;
            }
            let entry = Arc::new(SessionEntry::Message(MessageEntry {
                message,
                terminate: entry.terminate,
            }));
            *record = Arc::new(SessionRecord {
                id: record.id.clone(),
                seq: record.seq,
                parent_id: record.parent_id.clone(),
                timestamp_ms: record.timestamp_ms,
                entry,
                raw: record.raw.clone(),
            });
        }
        let mut validation_state = SessionState::default();
        for mutation in &mutations {
            validation_state.apply_mutation(mutation.clone())?;
        }
        let forked_backend = {
            let backend = self
                .inner
                .backend
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match backend.as_ref() {
                None => None,
                Some(backend) => {
                    let mut encoded = Vec::new();
                    for (index, mutation) in mutations.iter().enumerate() {
                        encoded.extend_from_slice(&encode_json_line(mutation, index + 2)?);
                    }
                    backend.fork_backend(&path, &header, &encoded)?
                }
            }
        };
        let modified_at = match forked_backend.as_ref() {
            Some(backend) => backend
                .modified_at_ms()?
                .unwrap_or(header.created_at as f64),
            None => header.created_at as f64,
        };
        let fork_path = match forked_backend.as_ref() {
            Some(backend) => backend.filesystem_path().map_or(path, Path::to_path_buf),
            None if self.inner.path.as_os_str().is_empty() => PathBuf::new(),
            None => path,
        };
        Ok(Self::from_parts(
            fork_path,
            header,
            validation_state,
            modified_at,
            forked_backend,
        ))
    }

    fn state(&self) -> MutexGuard<'_, SessionState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn commit(
        &self,
        state: &mut MutexGuard<'_, SessionState>,
        mutation: SessionMutation,
    ) -> Result<(), HistoryError> {
        validate_mutation_payload(&mutation)?;
        state.validate_mutation(&mutation)?;
        self.append_mutations(std::slice::from_ref(&mutation))?;
        state.apply_validated_mutation(mutation);
        Ok(())
    }

    fn commit_mutations(
        &self,
        state: &mut MutexGuard<'_, SessionState>,
        mutations: Vec<SessionMutation>,
    ) -> Result<(), HistoryError> {
        for mutation in &mutations {
            validate_mutation_payload(mutation)?;
        }
        state.validate_mutations(&mutations)?;
        self.append_mutations(&mutations)?;
        for mutation in mutations {
            state.apply_validated_mutation(mutation);
        }
        Ok(())
    }

    fn append_mutations(&self, mutations: &[SessionMutation]) -> Result<(), HistoryError> {
        if mutations.is_empty() {
            return Ok(());
        }
        let mut backend = self
            .inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(backend) = backend.as_mut() else {
            return Ok(());
        };
        let mut encoded = Vec::new();
        for (index, mutation) in mutations.iter().enumerate() {
            let line = encode_json_line(mutation, index + 2)?;
            encoded.extend_from_slice(&line);
        }
        backend.append_encoded(&encoded)
    }
}

enum TailRepair {
    None,
    AppendNewline,
    TruncateTo(usize),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum MutationKind {
    Entry,
    Record,
    Lane,
    Fact,
}

#[derive(Deserialize)]
struct MutationHead {
    kind: MutationKind,
}

#[derive(Deserialize)]
struct EntryHead {
    #[serde(rename = "type")]
    entry_type: crate::history::SessionEntryType,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EntryMutationFields {
    seq: u64,
    #[serde(
        default,
        deserialize_with = "crate::history::types::strict_optional::deserialize"
    )]
    lane: Option<String>,
    id: String,
    #[serde(
        rename = "parentId",
        deserialize_with = "crate::history::types::required_nullable::deserialize"
    )]
    parent_id: Option<String>,
    #[serde(rename = "timestamp", with = "crate::history::types::iso_timestamp_ms")]
    timestamp_ms: i64,
}

#[derive(Deserialize)]
struct RecordHead {
    #[serde(rename = "type")]
    record_type: crate::history::LaneRecordType,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordMutationFields {
    id: String,
    seq: u64,
    lane: String,
    #[serde(rename = "timestamp", with = "crate::history::types::iso_timestamp_ms")]
    timestamp_ms: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProvisionedEntryHead {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum UsageCause {
    Assistant,
    Compaction,
    BranchSummary,
    DeferredFetch,
    Tool,
    Hook,
    Adjustment,
}

#[derive(Deserialize)]
struct UsageHead {
    cause: UsageCause,
    usage: crate::history::SessionUsage,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttemptUsageFields {
    run_id: String,
    entry_id: String,
    attempt: u32,
    stop_reason: crate::history::SessionStopReason,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolUsageFields {
    run_id: String,
    entry_id: String,
    tool_call_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookUsageFields {
    run_id: String,
    entry_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdjustmentUsageFields {
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default)]
    entry_id: Option<String>,
    #[serde(default)]
    details: Option<Arc<RawValue>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OperationStartedFields {
    source_leaf_id: Option<String>,
    intent: Arc<RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunIntentFields {
    original_prompt: Vec<AgentMessage>,
    initial_messages: Vec<Arc<RawValue>>,
    #[serde(default)]
    system_prompt_override: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_raw_object")]
    resume_data: Option<Arc<RawValue>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompactionIntentFields {
    #[serde(default)]
    custom_instructions: Option<String>,
    result_entry_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NavigationIntentFields {
    target_id: Option<String>,
    summarize: bool,
    #[serde(default)]
    custom_instructions: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    summary_entry_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AbortRequestedFields {
    run_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OperationFinishedFields {
    run_id: String,
    outcome: crate::history::OperationOutcome,
    #[serde(default)]
    error: Option<crate::history::OperationError>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StepAttemptFields {
    run_id: String,
    step: crate::history::StepKind,
    attempt: u32,
    result_entry_id: String,
    #[serde(default)]
    compaction_reason: Option<crate::history::CompactionReason>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolStartedFields {
    run_id: String,
    assistant_entry_id: String,
    tool_index: usize,
    tool_call_id: String,
    tool_name: String,
    #[serde(deserialize_with = "deserialize_raw_object")]
    effective_args: Arc<RawValue>,
    result_entry_id: String,
    replay: crate::history::ToolReplay,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueEnqueuedFields {
    queue: crate::history::QueueKind,
    #[serde(default)]
    run_id: Option<String>,
    target: Arc<RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueCancelledFields {
    #[serde(default)]
    run_id: Option<String>,
    entry_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WriteDeferredFields {
    run_id: String,
    target: Arc<RawValue>,
}

fn deserialize_raw<T>(raw: &RawValue) -> Result<T, serde_json::Error>
where
    T: serde::de::DeserializeOwned,
{
    deserialize_shallow(raw.get().as_bytes())
}

fn deserialize_optional_raw_object<'de, D>(
    deserializer: D,
) -> Result<Option<Arc<RawValue>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<Arc<RawValue>>::deserialize(deserializer)?
        .map(validate_raw_object)
        .transpose()
}

fn deserialize_raw_object<'de, D>(deserializer: D) -> Result<Arc<RawValue>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    validate_raw_object(Arc::<RawValue>::deserialize(deserializer)?)
}

fn validate_raw_object<E>(value: Arc<RawValue>) -> Result<Arc<RawValue>, E>
where
    E: serde::de::Error,
{
    if pi_core::json::raw_value_kind(&value) != pi_core::json::JsonKind::Object {
        return Err(E::custom("expected a JSON object"));
    }
    Ok(value)
}

fn decode_session_entry(raw: &RawValue) -> Result<SessionEntry, serde_json::Error> {
    let head: EntryHead = deserialize_raw(raw)?;
    match head.entry_type {
        crate::history::SessionEntryType::Message => {
            deserialize_raw(raw).map(SessionEntry::Message)
        }
        crate::history::SessionEntryType::CustomMessage => {
            deserialize_raw(raw).map(SessionEntry::CustomMessage)
        }
        crate::history::SessionEntryType::ModelChange => {
            deserialize_raw(raw).map(SessionEntry::ModelChange)
        }
        crate::history::SessionEntryType::ThinkingLevelChange => {
            deserialize_raw(raw).map(SessionEntry::ThinkingLevelChange)
        }
        crate::history::SessionEntryType::ActiveToolsChange => {
            deserialize_raw(raw).map(SessionEntry::ActiveToolsChange)
        }
        crate::history::SessionEntryType::Compaction => {
            deserialize_raw(raw).map(SessionEntry::Compaction)
        }
        crate::history::SessionEntryType::BranchSummary => {
            deserialize_raw(raw).map(SessionEntry::BranchSummary)
        }
        crate::history::SessionEntryType::Custom => deserialize_raw(raw).map(SessionEntry::Custom),
        crate::history::SessionEntryType::ContextEdit => {
            deserialize_raw(raw).map(SessionEntry::ContextEdit)
        }
    }
}

fn decode_provisioned_entry(raw: &RawValue) -> Result<ProvisionedEntry, serde_json::Error> {
    let head: ProvisionedEntryHead = deserialize_raw(raw)?;
    Ok(ProvisionedEntry {
        id: head.id,
        entry: Arc::new(decode_session_entry(raw)?),
    })
}

fn decode_operation_intent(
    raw: &RawValue,
) -> Result<crate::history::OperationIntent, serde_json::Error> {
    #[derive(Deserialize)]
    struct Head {
        kind: crate::history::OperationKind,
    }

    match deserialize_raw::<Head>(raw)?.kind {
        crate::history::OperationKind::Run => {
            let fields: RunIntentFields = deserialize_raw(raw)?;
            let initial_messages = fields
                .initial_messages
                .iter()
                .map(|message| decode_provisioned_entry(message))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(crate::history::OperationIntent::Run {
                original_prompt: fields.original_prompt,
                initial_messages,
                system_prompt_override: fields.system_prompt_override,
                resume_data: fields.resume_data,
            })
        }
        crate::history::OperationKind::Compaction => {
            let fields: CompactionIntentFields = deserialize_raw(raw)?;
            Ok(crate::history::OperationIntent::Compaction {
                custom_instructions: fields.custom_instructions,
                result_entry_id: fields.result_entry_id,
            })
        }
        crate::history::OperationKind::Navigation => {
            let fields: NavigationIntentFields = deserialize_raw(raw)?;
            Ok(crate::history::OperationIntent::Navigation {
                target_id: fields.target_id,
                summarize: fields.summarize,
                custom_instructions: fields.custom_instructions,
                label: fields.label,
                summary_entry_id: fields.summary_entry_id,
            })
        }
    }
}

fn decode_usage_record(raw: &RawValue) -> Result<crate::history::UsageRecord, serde_json::Error> {
    let head: UsageHead = deserialize_raw(raw)?;
    let attribution = match head.cause {
        UsageCause::Assistant => {
            let fields: AttemptUsageFields = deserialize_raw(raw)?;
            crate::history::UsageAttribution::Assistant {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
                attempt: fields.attempt,
                stop_reason: fields.stop_reason,
            }
        }
        UsageCause::Compaction => {
            let fields: AttemptUsageFields = deserialize_raw(raw)?;
            crate::history::UsageAttribution::Compaction {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
                attempt: fields.attempt,
                stop_reason: fields.stop_reason,
            }
        }
        UsageCause::BranchSummary => {
            let fields: AttemptUsageFields = deserialize_raw(raw)?;
            crate::history::UsageAttribution::BranchSummary {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
                attempt: fields.attempt,
                stop_reason: fields.stop_reason,
            }
        }
        UsageCause::DeferredFetch => {
            let fields: AttemptUsageFields = deserialize_raw(raw)?;
            crate::history::UsageAttribution::DeferredFetch {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
                attempt: fields.attempt,
                stop_reason: fields.stop_reason,
            }
        }
        UsageCause::Tool => {
            let fields: ToolUsageFields = deserialize_raw(raw)?;
            crate::history::UsageAttribution::Tool {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
                tool_call_id: fields.tool_call_id,
            }
        }
        UsageCause::Hook => {
            let fields: HookUsageFields = deserialize_raw(raw)?;
            crate::history::UsageAttribution::Hook {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
            }
        }
        UsageCause::Adjustment => {
            let fields: AdjustmentUsageFields = deserialize_raw(raw)?;
            crate::history::UsageAttribution::Adjustment {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
                details: fields.details,
            }
        }
    };
    Ok(crate::history::UsageRecord {
        usage: head.usage,
        attribution,
    })
}

fn decode_lane_record_entry(raw: &RawValue) -> Result<LaneRecordEntry, serde_json::Error> {
    let head: RecordHead = deserialize_raw(raw)?;
    match head.record_type {
        crate::history::LaneRecordType::OperationStarted => {
            let fields: OperationStartedFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::OperationStarted {
                source_leaf_id: fields.source_leaf_id,
                intent: decode_operation_intent(&fields.intent)?,
            })
        }
        crate::history::LaneRecordType::AbortRequested => {
            let fields: AbortRequestedFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::AbortRequested {
                run_id: fields.run_id,
            })
        }
        crate::history::LaneRecordType::OperationFinished => {
            let fields: OperationFinishedFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::OperationFinished {
                run_id: fields.run_id,
                outcome: fields.outcome,
                error: fields.error,
            })
        }
        crate::history::LaneRecordType::StepAttempt => {
            let fields: StepAttemptFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::StepAttempt {
                run_id: fields.run_id,
                step: fields.step,
                attempt: fields.attempt,
                result_entry_id: fields.result_entry_id,
                compaction_reason: fields.compaction_reason,
            })
        }
        crate::history::LaneRecordType::ToolStarted => {
            let fields: ToolStartedFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::ToolStarted {
                run_id: fields.run_id,
                assistant_entry_id: fields.assistant_entry_id,
                tool_index: fields.tool_index,
                tool_call_id: fields.tool_call_id,
                tool_name: fields.tool_name,
                effective_args: fields.effective_args,
                result_entry_id: fields.result_entry_id,
                replay: fields.replay,
            })
        }
        crate::history::LaneRecordType::QueueEnqueued => {
            let fields: QueueEnqueuedFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::QueueEnqueued {
                queue: fields.queue,
                run_id: fields.run_id,
                target: decode_provisioned_entry(&fields.target)?,
            })
        }
        crate::history::LaneRecordType::QueueCancelled => {
            let fields: QueueCancelledFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::QueueCancelled {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
            })
        }
        crate::history::LaneRecordType::WriteDeferred => {
            let fields: WriteDeferredFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::WriteDeferred {
                run_id: fields.run_id,
                target: decode_provisioned_entry(&fields.target)?,
            })
        }
        crate::history::LaneRecordType::Usage => {
            decode_usage_record(raw).map(LaneRecordEntry::Usage)
        }
    }
}

pub(crate) fn decode_session_record(
    raw: Arc<RawValue>,
) -> Result<SessionRecord, serde_json::Error> {
    let fields: EntryMutationFields = deserialize_raw(&raw)?;
    let entry = decode_session_entry(&raw)?;
    Ok(SessionRecord {
        id: fields.id,
        seq: fields.seq,
        parent_id: fields.parent_id,
        timestamp_ms: fields.timestamp_ms,
        entry: Arc::new(entry),
        raw: Some(raw),
    })
}

enum MutationDecodeError {
    Json(serde_json::Error),
}

impl MutationDecodeError {
    fn is_torn_json(&self) -> bool {
        matches!(self, Self::Json(error) if error.is_syntax() || error.is_eof())
    }

    fn message(self) -> String {
        match self {
            Self::Json(error) => error.to_string(),
        }
    }
}

pub(crate) fn decode_mutation_raw(
    raw: Arc<RawValue>,
) -> Result<SessionMutation, serde_json::Error> {
    let head: MutationHead = deserialize_raw(&raw)?;
    match head.kind {
        MutationKind::Entry => {
            let fields: EntryMutationFields = deserialize_raw(&raw)?;
            let lane = fields.lane;
            Ok(SessionMutation::Entry {
                lane,
                record: Arc::new(decode_session_record(raw)?),
            })
        }
        MutationKind::Record => {
            let fields: RecordMutationFields = deserialize_raw(&raw)?;
            let record = decode_lane_record_entry(&raw)?;
            Ok(SessionMutation::Record {
                record: Arc::new(LaneRecord {
                    id: fields.id,
                    seq: fields.seq,
                    lane: fields.lane,
                    timestamp_ms: fields.timestamp_ms,
                    record: Arc::new(record),
                }),
            })
        }
        MutationKind::Lane => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct LaneFields {
                seq: u64,
                lane: String,
                #[serde(
                    deserialize_with = "crate::history::types::required_nullable::deserialize"
                )]
                leaf_id: Option<String>,
            }
            let fields: LaneFields = deserialize_raw(&raw)?;
            Ok(SessionMutation::Lane {
                seq: fields.seq,
                lane: fields.lane,
                leaf_id: fields.leaf_id,
            })
        }
        MutationKind::Fact => {
            #[derive(Deserialize)]
            struct FactFields {
                seq: u64,
                #[serde(flatten)]
                fact: crate::history::SessionFact,
            }
            let fields: FactFields = deserialize_raw(&raw)?;
            Ok(SessionMutation::Fact {
                seq: fields.seq,
                fact: fields.fact,
            })
        }
    }
}

fn decode_mutation(
    line: &[u8],
    _source: &Arc<[u8]>,
) -> Result<SessionMutation, MutationDecodeError> {
    let raw: Arc<RawValue> = deserialize_shallow(line).map_err(MutationDecodeError::Json)?;
    decode_mutation_raw(raw).map_err(MutationDecodeError::Json)
}

fn deserialize_shallow<'de, T>(line: &'de [u8]) -> Result<T, serde_json::Error>
where
    T: Deserialize<'de>,
{
    let mut deserializer = serde_json::Deserializer::from_slice(line);
    deserializer.disable_recursion_limit();
    let value = T::deserialize(serde_stacker::Deserializer::new(&mut deserializer))?;
    deserializer.end()?;
    Ok(value)
}

fn decode_mutations_parallel(
    lines: &[&[u8]],
    source: &Arc<[u8]>,
    mode: ReadMode,
) -> Vec<Result<SessionMutation, MutationDecodeError>> {
    let workers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(PARALLEL_REPLAY_MAX_WORKERS)
        .min(lines.len());
    if workers <= 1 {
        return lines.iter().map(|line| mode.decode(line, source)).collect();
    }

    let chunk_size = lines.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let handles = lines
            .chunks(chunk_size)
            .map(|chunk| {
                let source = Arc::clone(source);
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|line| mode.decode(line, &source))
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>();
        let mut decoded = Vec::with_capacity(lines.len());
        for handle in handles {
            match handle.join() {
                Ok(mut chunk) => decoded.append(&mut chunk),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        decoded
    })
}

fn replay_capacities(lines: &[&[u8]]) -> (usize, usize) {
    let mut entries = 0usize;
    let mut records = 0usize;
    let mut unclassified = 0usize;
    for line in lines {
        if line.starts_with(br#"{"kind":"entry","#) {
            entries += 1;
        } else if line.starts_with(br#"{"kind":"record","#) {
            records += 1;
        } else if !line.starts_with(br#"{"kind":"lane","#)
            && !line.starts_with(br#"{"kind":"fact","#)
        {
            // Alternate valid whitespace or field ordering is decoded by the
            // compatibility path. Preserve the old balanced estimate for
            // those lines rather than assuming their mutation kind.
            unclassified += 1;
        }
    }
    (
        entries + unclassified.div_ceil(2),
        records + unclassified / 2,
    )
}

fn load_file(path: &Path) -> Result<(SessionHeader, SessionState, TailRepair), HistoryError> {
    load_file_for(path, ReadMode::Complete)
}

#[derive(Clone, Copy)]
enum ReadMode {
    Complete,
    Transcript,
}

impl ReadMode {
    fn decode(
        self,
        line: &[u8],
        source: &Arc<[u8]>,
    ) -> Result<SessionMutation, MutationDecodeError> {
        if matches!(self, Self::Transcript)
            && let Ok(custom) = super::transcript::decode_custom_mutation(line)
        {
            return Ok(custom);
        }
        decode_mutation(line, source)
    }
}

fn load_file_for(
    path: &Path,
    mode: ReadMode,
) -> Result<(SessionHeader, SessionState, TailRepair), HistoryError> {
    load_bytes(Arc::from(std::fs::read(path)?), mode)
}

fn load_file_from_handle(
    file: &std::fs::File,
) -> Result<(SessionHeader, SessionState, TailRepair), HistoryError> {
    let mut reader = file.try_clone()?;
    reader.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes)?;
    load_bytes(Arc::from(bytes), ReadMode::Complete)
}

fn load_bytes(
    bytes: Arc<[u8]>,
    mode: ReadMode,
) -> Result<(SessionHeader, SessionState, TailRepair), HistoryError> {
    if bytes.is_empty() {
        return Err(HistoryError::MissingHeader);
    }
    let mut lines = bytes.split(|byte| *byte == b'\n').collect::<Vec<_>>();
    let terminated = bytes.ends_with(b"\n");
    if terminated {
        lines.pop();
    }
    let Some(header_line) = lines.first() else {
        return Err(HistoryError::MissingHeader);
    };
    let header = decode_header_line(header_line, 1)?;

    let mutation_count = lines.len().saturating_sub(1);
    let (entry_capacity, record_capacity) = replay_capacities(&lines[1..]);
    let mut state =
        SessionState::with_replay_capacities(mutation_count, entry_capacity, record_capacity);
    let mut offset = header_line.len() + usize::from(lines.len() > 1 || terminated);
    let mut decoded = (lines.len().saturating_sub(1) >= PARALLEL_REPLAY_MIN_MUTATIONS
        && bytes.len() >= PARALLEL_REPLAY_MIN_BYTES)
        .then(|| decode_mutations_parallel(&lines[1..], &bytes, mode).into_iter());
    for (index, line) in lines.iter().enumerate().skip(1) {
        let line_number = index + 1;
        let is_last = index == lines.len() - 1;
        let result = decoded.as_mut().map_or_else(
            || mode.decode(line, &bytes),
            |decoded| {
                decoded
                    .next()
                    .expect("parallel replay decoder preserves line count")
            },
        );
        let mutation = match result {
            Ok(mutation) => mutation,
            Err(error) if is_last && error.is_torn_json() => {
                return Ok((header, state, TailRepair::TruncateTo(offset)));
            }
            Err(error) => {
                return Err(HistoryError::InvalidJson {
                    line: line_number,
                    message: error.message(),
                });
            }
        };
        validate_ambiguous_optional_fields(line, &mutation, line_number)?;
        validate_mutation_shape(&mutation, line_number)?;
        state
            .apply_mutation(mutation)
            .map_err(|error| HistoryError::InvalidJson {
                line: line_number,
                message: error.to_string(),
            })?;
        offset = offset.saturating_add(line.len() + usize::from(!is_last || terminated));
    }
    let repair = if terminated {
        TailRepair::None
    } else {
        TailRepair::AppendNewline
    };
    Ok((header, state, repair))
}

fn validate_ambiguous_optional_fields(
    line_bytes: &[u8],
    mutation: &SessionMutation,
    line: usize,
) -> Result<(), HistoryError> {
    let field = match mutation {
        SessionMutation::Entry { lane: None, .. } => Some("lane"),
        SessionMutation::Fact {
            fact: SessionFact::Name { name: None },
            ..
        } => Some("name"),
        SessionMutation::Fact {
            fact: SessionFact::Label { label: None, .. },
            ..
        } => Some("label"),
        _ => None,
    };
    let Some(field) = field else {
        return Ok(());
    };
    #[derive(Deserialize)]
    struct LaneField {
        #[serde(
            default,
            deserialize_with = "crate::history::types::strict_optional::deserialize"
        )]
        lane: Option<String>,
    }
    #[derive(Deserialize)]
    struct NameField {
        #[serde(
            default,
            deserialize_with = "crate::history::types::strict_optional::deserialize"
        )]
        name: Option<String>,
    }
    #[derive(Deserialize)]
    struct LabelField {
        #[serde(
            default,
            deserialize_with = "crate::history::types::strict_optional::deserialize"
        )]
        label: Option<String>,
    }

    let result = match field {
        "lane" => deserialize_shallow::<LaneField>(line_bytes).map(|field| field.lane),
        "name" => deserialize_shallow::<NameField>(line_bytes).map(|field| field.name),
        "label" => deserialize_shallow::<LabelField>(line_bytes).map(|field| field.label),
        _ => unreachable!("optional field match is exhaustive"),
    };
    let _ = result.map_err(|error| HistoryError::InvalidJson {
        line,
        message: error.to_string(),
    })?;
    Ok(())
}

pub(crate) fn validate_header(header: &SessionHeader) -> Result<(), HistoryError> {
    header.initial_active_tools()?;
    if header.version != SESSION_SCHEMA_VERSION {
        return Err(HistoryError::UnsupportedSchema(header.version));
    }
    if header.created_at < 0
        || u64::try_from(header.created_at).is_ok_and(|value| value > MAX_SAFE_INTEGER)
    {
        return Err(HistoryError::InvalidPayload(
            "header createdAt must be a non-negative safe integer".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn decode_header_line(
    line_bytes: &[u8],
    line: usize,
) -> Result<SessionHeader, HistoryError> {
    let raw: Arc<RawValue> =
        deserialize_shallow(line_bytes).map_err(|error| HistoryError::InvalidJson {
            line,
            message: error.to_string(),
        })?;
    if pi_core::json::raw_value_kind(&raw) != pi_core::json::JsonKind::Object {
        return Err(HistoryError::MissingHeader);
    }
    let header: SessionHeader =
        deserialize_raw(&raw).map_err(|error| HistoryError::InvalidJson {
            line,
            message: error.to_string(),
        })?;
    validate_header(&header)?;
    Ok(header)
}

fn validate_mutation_shape(mutation: &SessionMutation, line: usize) -> Result<(), HistoryError> {
    if mutation.seq() == 0 || mutation.seq() > MAX_SAFE_INTEGER {
        return Err(HistoryError::InvalidJson {
            line,
            message: "session mutation has invalid seq".to_string(),
        });
    }
    let timestamp = match mutation {
        SessionMutation::Entry { record, .. } => Some(record.timestamp_ms),
        SessionMutation::Record { record } => Some(record.timestamp_ms),
        SessionMutation::Lane { .. } | SessionMutation::Fact { .. } => None,
    };
    if timestamp.is_some_and(|timestamp| {
        timestamp < 0 || u64::try_from(timestamp).is_ok_and(|value| value > MAX_SAFE_INTEGER)
    }) {
        return Err(HistoryError::InvalidJson {
            line,
            message: "session mutation has invalid timestamp".to_string(),
        });
    }
    Ok(())
}

fn encode_json_line<T: Serialize>(value: &T, line: usize) -> Result<Vec<u8>, HistoryError> {
    let mut encoded = serde_json::to_vec(value).map_err(|error| HistoryError::InvalidJson {
        line,
        message: error.to_string(),
    })?;
    encoded.push(b'\n');
    Ok(encoded)
}

pub(super) fn write_json_line<T: Serialize>(
    writer: &mut impl Write,
    value: &T,
    line: usize,
) -> Result<(), HistoryError> {
    serde_json::to_writer(&mut *writer, value).map_err(|error| HistoryError::InvalidJson {
        line,
        message: error.to_string(),
    })?;
    writer.write_all(b"\n")?;
    Ok(())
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

pub(super) fn sibling_temporary_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map_or_else(|| "session".into(), |name| name.to_os_string());
    name.push(".tmp");
    path.with_file_name(name)
}

pub(super) fn file_modified_at(path: &Path) -> Result<f64, HistoryError> {
    Ok(metadata_modified_at(&std::fs::metadata(path)?))
}

fn metadata_modified_at(metadata: &std::fs::Metadata) -> f64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |duration| duration.as_secs_f64() * 1_000.0)
}

pub fn normalize_entry_for_commit(
    entry: &SharedSessionEntry,
    timestamp_ms: i64,
) -> Result<SharedSessionEntry, HistoryError> {
    let SessionEntry::Compaction(compaction) = entry.as_ref() else {
        return Ok(Arc::clone(entry));
    };
    let Some(system) = &compaction.system_message else {
        return Ok(Arc::clone(entry));
    };
    if system.timestamp_ms() == Some(timestamp_ms) {
        return Ok(Arc::clone(entry));
    }

    let mut normalized = entry.as_ref().clone();
    let SessionEntry::Compaction(compaction) = &mut normalized else {
        unreachable!("bounded copy preserves the session entry variant");
    };
    let system = compaction
        .system_message
        .as_ref()
        .expect("checked compaction system message");
    compaction.system_message = Some(
        system
            .with_timestamp(timestamp_ms)
            .map_err(HistoryError::from)?,
    );
    Ok(Arc::new(normalized))
}

#[cfg(test)]
mod tests {
    use pi_core::{Message, UserMessage};

    use super::*;
    use crate::history::{EntryOrder, HeaderKind, SessionEntryType};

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

    fn message_entry(message: Message) -> SessionEntry {
        SessionEntry::message(AgentMessage::from_message(message).unwrap())
    }

    fn writer_state(store: &SessionStore) -> (bool, usize) {
        let backend = store.inner.backend.lock().unwrap();
        backend
            .as_ref()
            .map_or((false, 0), |backend| backend.test_writer_state())
    }

    #[test]
    fn record_batches_validate_ids_and_open_operations_before_persisting() {
        use crate::history::{OperationIntent, OperationOutcome};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let store = SessionStore::create(&path, header()).unwrap();
        let started = |id: &str| NewLaneRecord {
            id: id.into(),
            lane: MAIN_LANE.into(),
            record: Arc::new(LaneRecordEntry::OperationStarted {
                source_leaf_id: None,
                intent: OperationIntent::Run {
                    original_prompt: Vec::new(),
                    initial_messages: Vec::new(),
                    system_prompt_override: None,
                    resume_data: None,
                },
            }),
        };
        let before = std::fs::read(&path).unwrap();
        assert!(matches!(
            store.append_records_batch([started("same"), started("same")]),
            Err(HistoryError::AlreadyExists(_))
        ));
        assert!(matches!(
            store.append_records_batch([started("first"), started("second")]),
            Err(HistoryError::Storage(_))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(store.load().unwrap().records.is_empty());
        let records = store
            .append_records_batch([
                started("first"),
                NewLaneRecord {
                    id: "finished".into(),
                    lane: MAIN_LANE.into(),
                    record: Arc::new(LaneRecordEntry::OperationFinished {
                        run_id: "first".into(),
                        outcome: OperationOutcome::Completed,
                        error: None,
                    }),
                },
                started("second"),
            ])
            .unwrap();
        assert_eq!(
            records.iter().map(|record| record.seq).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(
            store.find_open_operations(MAIN_LANE, None).unwrap(),
            vec![records[2].clone()]
        );
        assert_eq!(SessionStore::read(&path).unwrap().records, records);
    }

    #[test]
    fn concurrent_ordinary_batches_timestamp_in_parent_sequence_order() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicI64, Ordering};

        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::create_deferred(directory.path().join("session.jsonl"), header())
            .unwrap();
        let clock = Arc::new(AtomicI64::new(0));
        let entered_hook = Arc::new(Barrier::new(2));
        let release_hook = Arc::new(Barrier::new(2));
        let delayed = std::thread::spawn({
            let store = store.clone();
            let clock = Arc::clone(&clock);
            let entered_hook = Arc::clone(&entered_hook);
            let release_hook = Arc::clone(&release_hook);
            move || {
                store
                    .append_shared_batch_records_with(
                        [Arc::new(message_entry(Message::User(UserMessage::text(
                            "delayed child",
                            1,
                        ))))],
                        || clock.fetch_add(1, Ordering::SeqCst) + 1,
                        || {
                            entered_hook.wait();
                            release_hook.wait();
                        },
                    )
                    .unwrap()
                    .pop()
                    .unwrap()
            }
        });

        entered_hook.wait();
        let parent = store
            .append_shared_batch_records_with(
                [Arc::new(message_entry(Message::User(UserMessage::text(
                    "parent", 2,
                ))))],
                || clock.fetch_add(1, Ordering::SeqCst) + 1,
                || {},
            )
            .unwrap()
            .pop()
            .unwrap();
        release_hook.wait();
        let child = delayed.join().unwrap();

        assert!(parent.seq < child.seq);
        assert_eq!(child.parent_id.as_deref(), Some(parent.id.as_str()));
        assert!(
            parent.timestamp_ms <= child.timestamp_ms,
            "child timestamp {} preceded parent timestamp {}",
            child.timestamp_ms,
            parent.timestamp_ms
        );
    }

    #[test]
    fn bounded_branch_queries_preserve_direction_filters_and_stop_conditions() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::create_deferred(directory.path().join("session.jsonl"), header())
            .unwrap();
        let ids = store
            .append_batch((0..4096).map(|i| {
                message_entry(Message::User(UserMessage::text(format!("message-{i}"), i)))
            }))
            .unwrap();
        store.create_lane("worker", Some(&ids[63])).unwrap();
        let query = BranchQuery {
            entries: EntryQuery {
                limit: Some(3),
                ..Default::default()
            },
            ..Default::default()
        };
        let get_ids = |records: Vec<SharedSessionRecord>| {
            records
                .into_iter()
                .map(|record| record.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            get_ids(store.find_entries_on_branch(&query).unwrap()),
            ids[4093..].iter().rev().cloned().collect::<Vec<_>>()
        );
        assert_eq!(
            get_ids(store.find_entries_on_lane_branch("worker", &query).unwrap()),
            ids[61..64].iter().rev().cloned().collect::<Vec<_>>()
        );
        let oldest = BranchQuery {
            entries: EntryQuery {
                order: EntryOrder::OldestFirst,
                ..query.entries.clone()
            },
            ..query.clone()
        };
        assert_eq!(
            get_ids(store.find_entries_on_branch(&oldest).unwrap()),
            ids[..3]
        );
        let stop = BranchQuery {
            stop_at_id: Some(ids[4094].clone()),
            ..query.clone()
        };
        assert_eq!(
            get_ids(store.find_entries_on_branch(&stop).unwrap()),
            [ids[4095].clone(), ids[4094].clone()]
        );
        let after = BranchQuery {
            entries: EntryQuery {
                after_seq: Some(4094),
                ..query.entries.clone()
            },
            ..query
        };
        assert_eq!(
            get_ids(store.find_entries_on_branch(&after).unwrap()),
            ids[4090..4093].iter().rev().cloned().collect::<Vec<_>>()
        );
        let after_oldest = BranchQuery {
            entries: EntryQuery {
                order: EntryOrder::OldestFirst,
                ..after.entries.clone()
            },
            ..after
        };
        assert_eq!(
            get_ids(store.find_entries_on_branch(&after_oldest).unwrap()),
            ids[4094..]
        );
        store.append_custom_entry("boundary", None).unwrap();
        let last = store
            .append_message(Message::User(UserMessage::text("after custom", 4097)))
            .unwrap();
        let filtered = BranchQuery {
            entries: EntryQuery {
                entry_type: Some(SessionEntryType::Message),
                limit: Some(50),
                ..Default::default()
            },
            stop_at_type: Some(SessionEntryType::Custom),
            ..Default::default()
        };
        assert_eq!(
            get_ids(store.find_entries_on_branch(&filtered).unwrap()),
            [last]
        );
    }

    #[test]
    fn opened_store_acquires_write_access_lazily_and_clones_share_the_writer() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let created = SessionStore::create(&path, header()).unwrap();
        created
            .append_message(Message::User(UserMessage::text("one", 1)))
            .unwrap();
        #[cfg(unix)]
        assert_eq!(writer_state(&created), (true, 0));
        drop(created);

        let opened = SessionStore::open_handle(&path).unwrap();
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
            SessionStore::read(&path).unwrap().entries
        );
        assert_eq!(shared.stats().message_count, 3);
    }

    #[test]
    #[cfg(unix)]
    fn readonly_store_opens_without_a_writer_and_permission_changes_invalidate_it() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let store = SessionStore::create(&path, header()).unwrap();
        store
            .append_message(Message::User(UserMessage::text("one", 1)))
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let read_only = SessionStore::open_handle(&path).unwrap();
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
            let store = SessionStore::create(&path, header()).unwrap();
            store
                .append_message(Message::User(UserMessage::text("one", 1)))
                .unwrap();
            let entries = store.load().unwrap().entries;
            let previous = directory.path().join("previous.jsonl");
            if replace {
                std::fs::rename(&path, &previous).unwrap();
                drop(SessionStore::create(&path, header()).unwrap());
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
                assert_eq!(SessionStore::read(&previous).unwrap().entries, entries);
            }
        }
    }

    #[test]
    fn failed_sync_keeps_live_state_unchanged_and_requires_replaying_written_records() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let store = SessionStore::create(&path, header()).unwrap();
        store
            .append_message(Message::User(UserMessage::text("one", 1)))
            .unwrap();
        {
            let mut backend = store.inner.backend.lock().unwrap();
            backend.as_mut().unwrap().test_set_fail_sync();
        }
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

        let recovered = SessionStore::open_handle(&path).unwrap();
        assert_eq!(recovered.stats().message_count, 2);
        recovered
            .append_message(Message::User(UserMessage::text("after recovery", 3)))
            .unwrap();
        assert_eq!(SessionStore::read(path).unwrap().messages().len(), 3);
    }

    #[test]
    fn fork_reuses_validated_state_without_retaining_the_source_replay_buffer() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("source.jsonl");
        let created = SessionStore::create(&path, header()).unwrap();
        let first = created
            .append_message(
                AgentMessage::custom(crate::test_raw_json(serde_json::json!({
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
        let source = SessionStore::open_handle(&path).unwrap();
        for (index, options) in [
            ForkOptions::Tree,
            ForkOptions::Branch {
                entry_id: Some(first.clone()),
                position: Some(crate::history::ForkPosition::At),
            },
        ]
        .into_iter()
        .enumerate()
        {
            let destination = directory.path().join(format!("fork-{index}.jsonl"));
            let fork = source.fork(&destination, header(), &options).unwrap();
            let actual = fork.load().unwrap();
            let persisted = SessionStore::read(&destination).unwrap();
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
                SessionStore::read(&destination).unwrap().entries.len(),
                actual.entries.len() + 1
            );
        }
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

            let (store, document) = SessionStore::open(&path).unwrap();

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
            assert_eq!(
                serde_json::to_value(&document.header).unwrap()["legacyParentSessionPath"],
                serde_json::json!("/old/parent.jsonl")
            );
        }
    }

    #[test]
    fn deferred_log_materializes_all_staged_mutations_once() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested/session.jsonl");
        let log = SessionStore::create_deferred(&path, header()).unwrap();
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

        let (_, reopened) = SessionStore::open(&path).unwrap();
        assert_eq!(reopened.messages().len(), 2);
        assert_eq!(reopened.labels.get(&id).map(String::as_str), Some("first"));
    }

    #[test]
    fn open_handle_replays_once_and_defers_document_materialization() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let log = SessionStore::create(&path, header()).unwrap();
        let id = log
            .append_message(Message::User(UserMessage::text("hello", 1)))
            .unwrap();
        drop(log);

        let reopened = SessionStore::open_handle(&path).unwrap();

        assert_eq!(reopened.leaf_id().as_deref(), Some(id.as_str()));
        assert_eq!(reopened.load().unwrap().messages().len(), 1);
    }

    #[test]
    fn shared_document_is_stable_until_the_next_mutation() {
        let directory = tempfile::tempdir().unwrap();
        let log = SessionStore::create_deferred(directory.path().join("session.jsonl"), header())
            .unwrap();
        log.append_message(Message::User(UserMessage::text("first", 1)))
            .unwrap();

        let first = log.shared_document().unwrap();
        let same_revision = log.shared_document().unwrap();
        assert!(Arc::ptr_eq(&first, &same_revision));
        assert_eq!(first.messages().len(), 1);

        log.append_message(Message::User(UserMessage::text("second", 2)))
            .unwrap();
        let next_revision = log.shared_document().unwrap();
        assert!(!Arc::ptr_eq(&first, &next_revision));
        assert_eq!(first.messages().len(), 1);
        assert_eq!(next_revision.messages().len(), 2);
        assert!(Arc::ptr_eq(&next_revision, &log.shared_document().unwrap()));
    }

    #[test]
    fn shared_document_matches_owned_document_across_mutations() {
        use crate::history::{SessionUsage, UsageAttribution, UsageRecord};

        fn assert_same(actual: &SessionDocument, expected: &SessionDocument) {
            assert_eq!(actual.header, expected.header);
            assert_eq!(actual.entries, expected.entries);
            assert_eq!(actual.records, expected.records);
            assert_eq!(actual.lanes, expected.lanes);
            assert_eq!(actual.log, expected.log);
            assert_eq!(actual.name, expected.name);
            assert_eq!(actual.labels, expected.labels);
            assert_eq!(actual.stats, expected.stats);
        }

        for retain_snapshots in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("session.jsonl");
            let log = SessionStore::create_deferred(&path, header()).unwrap();
            let mut retained = Vec::new();
            let mut check = || {
                let actual = log.shared_document().unwrap();
                let expected = log.load().unwrap();
                assert_same(&actual, &expected);
                if retain_snapshots {
                    retained.push((actual, expected));
                }
            };

            check();
            let root = log
                .append_message(Message::User(UserMessage::text("root", 1)))
                .unwrap();
            check();
            log.append_batch([
                message_entry(Message::User(UserMessage::text("second", 2))),
                message_entry(Message::User(UserMessage::text("third", 3))),
            ])
            .unwrap();
            log.append_custom_entry(
                "checkpoint",
                Some(crate::test_raw_json(serde_json::json!({"version": 1}))),
            )
            .unwrap();
            check();
            log.create_lane("worker", Some(&root)).unwrap();
            check();
            log.append_to_lane(
                message_entry(Message::User(UserMessage::text("worker", 4))),
                "worker",
            )
            .unwrap();
            check();
            log.branch(Some(&root)).unwrap();
            check();
            log.set_name(Some("first name".to_string())).unwrap();
            check();
            log.set_label(&root, Some("first label".to_string()))
                .unwrap();
            check();
            log.append_record(NewLaneRecord {
                id: "usage".to_string(),
                lane: MAIN_LANE.to_string(),
                record: Arc::new(LaneRecordEntry::Usage(UsageRecord {
                    usage: SessionUsage {
                        input: 10,
                        output: 5,
                        cache_read: 2,
                        cache_write: 3,
                        total_tokens: 20,
                        cost: pi_core::UsageCost {
                            total: 0.5,
                            ..pi_core::UsageCost::default()
                        },
                        ..SessionUsage::default()
                    },
                    attribution: UsageAttribution::Adjustment {
                        run_id: None,
                        entry_id: None,
                        details: None,
                    },
                })),
            })
            .unwrap();
            check();
            log.set_name(Some("renamed".to_string())).unwrap();
            log.set_label(&root, Some("relabeled".to_string())).unwrap();
            check();
            log.set_name(None).unwrap();
            log.set_label(&root, None).unwrap();
            log.move_lane("worker", None).unwrap();
            check();

            for (snapshot, expected) in retained {
                assert_same(&snapshot, &expected);
            }
            let current = log.shared_document().unwrap();
            assert!(log.branch(Some("missing")).is_err());
            assert!(Arc::ptr_eq(&current, &log.shared_document().unwrap()));
            log.materialize().unwrap();
            let (_, reopened) = SessionStore::open(&path).unwrap();
            assert_same(&current, &reopened);
        }
    }

    #[test]
    fn shared_document_refresh_does_not_modify_weakly_retained_snapshots() {
        let directory = tempfile::tempdir().unwrap();
        let log = SessionStore::create_deferred(directory.path().join("session.jsonl"), header())
            .unwrap();
        let previous = Arc::downgrade(&log.shared_document().unwrap());

        log.append_message(Message::User(UserMessage::text("next", 1)))
            .unwrap();
        let current = log.shared_document().unwrap();

        assert_eq!(current.messages().len(), 1);
        assert!(previous.upgrade().is_none());
    }

    #[test]
    fn parallel_replay_preserves_order_and_torn_tail_repair() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("large-session.jsonl");
        let log = SessionStore::create(&path, header()).unwrap();
        let payload = "x".repeat(512);
        log.append_batch((0..2_048).map(|index| {
            message_entry(Message::User(UserMessage::text(
                format!("{index}:{payload}"),
                index,
            )))
        }))
        .unwrap();
        drop(log);
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(br#"{"kind":"entry"#)
            .unwrap();

        let reopened = SessionStore::open_handle(&path).unwrap();
        let entries = reopened.branch_entries().unwrap();

        assert_eq!(entries.len(), 2_048);
        assert!(matches!(
            entries[0].entry.as_ref(),
            SessionEntry::Message(message)
                if matches!(message.message.as_standard(), Some(Message::User(user))
                    if user.content.iter().any(|block| matches!(block,
                        pi_core::ContentBlock::Text(text) if text.text.starts_with("0:"))))
        ));
        assert!(matches!(
            entries[2_047].entry.as_ref(),
            SessionEntry::Message(message)
                if matches!(message.message.as_standard(), Some(Message::User(user))
                    if user.content.iter().any(|block| matches!(block,
                        pi_core::ContentBlock::Text(text) if text.text.starts_with("2047:"))))
        ));
        assert!(std::fs::read(&path).unwrap().ends_with(b"\n"));
    }

    #[test]
    fn indexed_branch_and_context_match_document_without_materializing_it() {
        let directory = tempfile::tempdir().unwrap();
        let log = SessionStore::create_deferred(directory.path().join("session.jsonl"), header())
            .unwrap();
        let first = log
            .append_message(Message::User(UserMessage::text("first", 1)))
            .unwrap();
        let second = log
            .append_message(Message::User(UserMessage::text("second", 2)))
            .unwrap();
        log.branch(Some(&first)).unwrap();
        let sibling = log
            .append_message(Message::User(UserMessage::text("sibling", 3)))
            .unwrap();

        assert!(!log.state().has_cached_document());
        let indexed_branch = log.branch_entries().unwrap();
        let indexed_context = log.context().unwrap();
        let indexed_second_context = log
            .context_at_with_options(Some(&second), &SessionContextBuildOptions::default())
            .unwrap();
        assert!(!log.state().has_cached_document());

        let document = log.load().unwrap();
        let document_branch = document
            .branch()
            .unwrap()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(
            indexed_branch
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            [first.as_str(), sibling.as_str()]
        );
        assert_eq!(indexed_branch, document_branch);
        assert_eq!(indexed_context, document.context().unwrap());
        assert_eq!(
            indexed_second_context,
            document
                .context_at_with_options(Some(&second), &SessionContextBuildOptions::default())
                .unwrap()
        );
        assert!(!log.state().has_cached_document());
    }

    #[test]
    fn deferred_materialization_never_overwrites_a_racing_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let log = SessionStore::create_deferred(&path, header()).unwrap();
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
        let log =
            SessionStore::create_deferred(directory.path().join("source.jsonl"), header()).unwrap();
        let error = match log.fork(
            directory.path().join("fork.jsonl"),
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
        let log = SessionStore::create(&path, header()).unwrap();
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

        let (_, document) = SessionStore::open(&path).unwrap();
        assert_eq!(document.stats.message_count, 1);
        assert_eq!(document.labels.get(&id).map(String::as_str), Some("first"));
    }

    #[test]
    fn repairs_only_a_syntactically_torn_final_append() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let log = SessionStore::create(&path, header()).unwrap();
        log.append_message(Message::User(UserMessage::text("before", 1)))
            .unwrap();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"kind\":\"entry\"")
            .unwrap();

        let (reopened, document) = SessionStore::open(&path).unwrap();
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
        let log = SessionStore::create(&path, header()).unwrap();
        log.append_message(Message::User(UserMessage::text("before", 1)))
            .unwrap();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"kind\":\"entry\"")
            .unwrap();
        let before = std::fs::read(&path).unwrap();

        let document = SessionStore::read(&path).unwrap();

        assert_eq!(document.messages().len(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn preserves_agent_message_wire_extensions_across_jsonl_replay() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let log = SessionStore::create(&path, header()).unwrap();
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
        log.append_message(AgentMessage::custom(crate::test_raw_json(wire.clone())).unwrap())
            .unwrap();

        let (_, document) = SessionStore::open(&path).unwrap();
        assert_eq!(serde_json::to_value(&document.messages()[0]).unwrap(), wire);
    }

    #[test]
    fn rejects_optional_nulls_that_the_typescript_codec_rejects() {
        let directory = tempfile::tempdir().unwrap();
        let header_path = directory.path().join("invalid-header.jsonl");
        let invalid_header = serde_json::json!({
            "kind": "header",
            "version": 4,
            "id": "invalid-header",
            "createdAt": 1,
            "cwd": "/project",
            "parentSessionId": null
        });
        std::fs::write(&header_path, format!("{invalid_header}\n")).unwrap();
        let error = match SessionStore::open(&header_path) {
            Ok(_) => panic!("expected invalid header"),
            Err(error) => error,
        };
        assert!(matches!(error, HistoryError::InvalidJson { .. }));

        let fact_path = directory.path().join("invalid-fact.jsonl");
        let valid_header = serde_json::to_string(&header()).unwrap();
        let invalid_fact = serde_json::json!({
            "kind": "fact",
            "seq": 1,
            "fact": "name",
            "name": null
        });
        let original = format!("{valid_header}\n{invalid_fact}\n");
        std::fs::write(&fact_path, &original).unwrap();
        let error = match SessionStore::open(&fact_path) {
            Ok(_) => panic!("expected invalid fact"),
            Err(error) => error,
        };
        assert!(matches!(error, HistoryError::InvalidJson { .. }));
        assert_eq!(std::fs::read_to_string(fact_path).unwrap(), original);
    }

    #[test]
    fn direct_replay_keeps_required_nullable_fields_strict() {
        let directory = tempfile::tempdir().unwrap();
        let valid_header = serde_json::to_string(&header()).unwrap();
        for (name, mutation) in [
            (
                "missing-parent",
                serde_json::json!({
                    "kind": "entry",
                    "seq": 1,
                    "id": "entry",
                    "timestamp": 1,
                    "type": "message",
                    "message": {"role": "user", "content": "hello", "timestamp": 1}
                }),
            ),
            (
                "missing-leaf",
                serde_json::json!({
                    "kind": "lane",
                    "seq": 1,
                    "lane": "review"
                }),
            ),
        ] {
            let path = directory.path().join(format!("{name}.jsonl"));
            let original = format!("{valid_header}\n{mutation}\n");
            std::fs::write(&path, &original).unwrap();

            assert!(matches!(
                SessionStore::open(&path),
                Err(HistoryError::InvalidJson { .. })
            ));
            assert_eq!(std::fs::read_to_string(path).unwrap(), original);
        }
    }

    #[test]
    fn queries_and_persisted_lane_moves_follow_v4_rules() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let log = SessionStore::create(&path, header()).unwrap();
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
        let (_, reopened) = SessionStore::open(&path).unwrap();
        assert_eq!(reopened.context().unwrap().messages.len(), 2);
    }
}
