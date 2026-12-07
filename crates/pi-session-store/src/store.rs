//! Pure, backend-agnostic Pi v4 [`SessionStore`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use pi_core::Message;
use serde_json::{Value, value::RawValue};

use crate::backend::{
    ForkRollbackGuard, SessionBackendSpec, SessionJournalBackend, StagedSessionFork,
};
use crate::codec::{
    DecodedJsonl, encode_session_jsonl, normalize_entry_for_commit, validate_header,
    validate_mutation_shape,
};
use crate::state::SessionState;
use crate::validation::{
    validate_mutation_payload, validate_new_lane_record, validate_provisioned_entry,
};
use crate::{
    AgentMessage, BranchQuery, CustomEntry, EntryQuery, ForkOptions, HistoryError, LanePointer,
    LaneRecord, LaneRecordEntry, LogItem, MAIN_LANE, MessageEntry, NewLaneRecord, ProvisionedEntry,
    RecordQuery, SESSION_SCHEMA_VERSION, SessionContext, SessionContextBuildOptions,
    SessionDocument, SessionEntry, SessionEntryType, SessionFact, SessionHeader, SessionMutation,
    SessionRecord, SessionStats, SessionSummary, SharedLaneRecord, SharedSessionEntry,
    SharedSessionRecord, build_session_context, next_unique_id, now_ms,
};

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
            .field("session_id", &self.inner.header.id)
            .field("storage_key", &self.inner.storage_key)
            .field("session_file", &self.inner.session_file)
            .field("materialized", &self.is_materialized())
            .finish()
    }
}

struct SessionStoreInner {
    storage_key: Option<String>,
    session_file: Option<PathBuf>,
    header: SessionHeader,
    summary: SessionSummary,
    state: Mutex<SessionState>,
    backend: Mutex<Option<Box<dyn SessionJournalBackend>>>,
}

impl SessionStore {
    /// Creates a pure ephemeral session log with no persistence backend or external I/O.
    pub fn ephemeral(header: SessionHeader) -> Result<Self, HistoryError> {
        validate_header(&header)?;
        let modified_at = header.created_at as f64;
        Ok(Self::from_parts(
            None,
            None,
            header,
            SessionState::default(),
            modified_at,
            None,
        ))
    }

    /// Creates a fresh session log backed by a caller-supplied [`SessionJournalBackend`].
    pub fn with_backend(
        header: SessionHeader,
        backend: Box<dyn SessionJournalBackend>,
    ) -> Result<Self, HistoryError> {
        validate_header(&header)?;
        let storage_key = backend.storage_key();
        let session_file = backend.session_file().map(Path::to_path_buf);
        let modified_at = backend
            .modified_at_ms()?
            .unwrap_or(header.created_at as f64);
        Ok(Self::from_parts(
            storage_key,
            session_file,
            header,
            SessionState::default(),
            modified_at,
            Some(backend),
        ))
    }

    /// Rehydrates a session log from an externally loaded header and sequence of
    /// mutations, optionally attaching a live [`SessionJournalBackend`] for future writes.
    pub fn rehydrate(
        header: SessionHeader,
        mutations: Vec<SessionMutation>,
        modified_at_ms: Option<f64>,
        backend: Option<Box<dyn SessionJournalBackend>>,
    ) -> Result<Self, HistoryError> {
        validate_header(&header)?;
        let mut state = SessionState::with_replay_capacities(
            mutations.len(),
            mutations.len(),
            mutations.len() / 2,
        );
        for (index, mutation) in mutations.into_iter().enumerate() {
            let line = index + 2;
            validate_mutation_shape(&mutation, line)?;
            validate_mutation_payload(&mutation)?;
            state
                .apply_mutation(mutation)
                .map_err(|error| HistoryError::InvalidJson {
                    line,
                    message: error.to_string(),
                })?;
        }
        let storage_key = backend.as_ref().and_then(|b| b.storage_key());
        let session_file = backend
            .as_ref()
            .and_then(|b| b.session_file().map(Path::to_path_buf));
        let modified_at = match modified_at_ms {
            Some(value) => value,
            None => match backend.as_ref() {
                Some(b) => b.modified_at_ms()?.unwrap_or(header.created_at as f64),
                None => header.created_at as f64,
            },
        };
        Ok(Self::from_parts(
            storage_key,
            session_file,
            header,
            state,
            modified_at,
            backend,
        ))
    }

    /// Loads an existing session from `backend` via [`SessionJournalBackend::load`]
    /// and returns a live [`SessionStore`] attached to that same backend.
    pub fn open_backend(mut backend: Box<dyn SessionJournalBackend>) -> Result<Self, HistoryError> {
        let loaded = backend.load()?;
        Self::rehydrate(
            loaded.header,
            loaded.mutations,
            loaded.modified_at_ms,
            Some(backend),
        )
    }

    /// Constructs a [`SessionStore`] directly from a pre-decoded JSONL state without
    /// re-replaying mutations. Intended for JSONL adapters such as `pi-session-jsonl`.
    pub fn from_decoded(
        decoded: DecodedJsonl,
        modified_at_ms: f64,
        backend: Option<Box<dyn SessionJournalBackend>>,
    ) -> Result<Self, HistoryError> {
        validate_header(&decoded.header)?;
        let storage_key = backend.as_ref().and_then(|b| b.storage_key());
        let session_file = backend
            .as_ref()
            .and_then(|b| b.session_file().map(Path::to_path_buf));
        Ok(Self::from_parts(
            storage_key,
            session_file,
            decoded.header,
            decoded.state.state,
            modified_at_ms,
            backend,
        ))
    }

    fn from_parts(
        storage_key: Option<String>,
        session_file: Option<PathBuf>,
        header: SessionHeader,
        state: SessionState,
        modified_at: f64,
        backend: Option<Box<dyn SessionJournalBackend>>,
    ) -> Self {
        let summary = SessionSummary {
            id: header.id.clone(),
            created_at: header.created_at,
            modified_at,
            source_format: SESSION_SCHEMA_VERSION,
            storage_key: storage_key.clone(),
            session_file: session_file.clone(),
            parent_session_id: header.parent_session_id.clone(),
            metadata: header.metadata.clone(),
            wire_fields: header.extra.clone(),
        };
        Self {
            inner: Arc::new(SessionStoreInner {
                storage_key,
                session_file,
                header,
                summary,
                state: Mutex::new(state),
                backend: Mutex::new(backend),
            }),
        }
    }

    /// Canonical storage identity for active-session deduplication, if backed by storage.
    pub fn storage_key(&self) -> Option<&str> {
        self.inner.storage_key.as_deref()
    }

    /// Optional local filesystem path for file-backed journals (whether deferred or materialized).
    pub fn session_file(&self) -> Option<&Path> {
        self.inner.session_file.as_deref()
    }

    /// Returns the materialized local file path when backed by a materialized filesystem journal.
    pub fn materialized_file_path(&self) -> Option<PathBuf> {
        let backend = self
            .inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let backend = backend.as_ref()?;
        backend
            .is_materialized()
            .then(|| backend.session_file().map(Path::to_path_buf))
            .flatten()
    }

    /// Permanently retires the shared backend handles before an unpublished staged
    /// destination is rolled back.
    pub fn retire_for_rollback(&self) {
        let mut backend = self
            .inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(backend) = backend.as_mut() {
            backend.retire_for_rollback();
        }
    }

    /// Inspects the attached [`SessionJournalBackend`] under its lock.
    pub fn inspect_backend<R>(
        &self,
        inspect: impl FnOnce(Option<&(dyn SessionJournalBackend + 'static)>) -> R,
    ) -> R {
        let backend = self
            .inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inspect(backend.as_deref())
    }

    /// Mutably inspects the attached [`SessionJournalBackend`] under its lock.
    pub fn inspect_backend_mut<R>(
        &self,
        inspect: impl FnOnce(Option<&mut (dyn SessionJournalBackend + 'static)>) -> R,
    ) -> R {
        let mut backend = self
            .inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inspect(backend.as_deref_mut())
    }

    /// Requests a lazy sibling backend spec for `/new` from the attached backend, if any.
    pub fn allocate_sibling_backend_spec(
        &self,
        new_session_id: &str,
    ) -> Result<Option<SessionBackendSpec>, HistoryError> {
        let backend = self
            .inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match backend.as_ref() {
            Some(backend) => backend.allocate_sibling_backend_spec(new_session_id),
            None => Ok(None),
        }
    }

    /// Requests a lazy isolated-child backend spec from the attached backend, if any.
    pub fn spawn_isolated_backend_spec(
        &self,
        child_session_id: &str,
    ) -> Result<Option<SessionBackendSpec>, HistoryError> {
        let backend = self
            .inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match backend.as_ref() {
            Some(backend) => backend.spawn_isolated_backend_spec(child_session_id),
            None => Ok(None),
        }
    }

    /// Validates an isolated child locator against this store's backend namespace
    /// and returns its canonical storage key.
    pub fn validate_isolated_child_locator(&self, locator: &str) -> Result<String, HistoryError> {
        let backend = self
            .inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(backend) = backend.as_ref() else {
            return Err(HistoryError::Storage(
                "ephemeral session has no persistent isolated child namespace".to_string(),
            ));
        };
        backend.validate_isolated_child_locator(locator)
    }

    /// Opens a persisted isolated child belonging to this store's backend namespace.
    pub fn open_isolated_child(&self, locator: &str) -> Result<SessionStore, HistoryError> {
        let backend = self
            .inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(backend) = backend.as_ref() else {
            return Err(HistoryError::Storage(
                "ephemeral session has no persistent isolated child namespace".to_string(),
            ));
        };
        backend.open_isolated_child(locator)
    }

    pub fn id(&self) -> &str {
        &self.inner.header.id
    }

    pub fn header(&self) -> SessionHeader {
        self.inner.header.clone()
    }

    pub fn summary(&self) -> Result<SessionSummary, HistoryError> {
        let mut summary = self.inner.summary.clone();
        let backend = self
            .inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(backend) = backend.as_ref()
            && let Some(modified_at) = backend.modified_at_ms()?
        {
            summary.modified_at = modified_at;
        }
        Ok(summary)
    }

    pub fn is_materialized(&self) -> bool {
        self.inner
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|backend| backend.is_materialized())
    }

    /// Whether this log has an attached persistence backend. Pure ephemeral sessions return `false`.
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

    /// Encodes this session's header and full mutation log as Pi v4 JSONL UTF-8 text.
    pub fn encode_jsonl(&self) -> Result<String, HistoryError> {
        let mutations = self.state().mutations();
        encode_session_jsonl(&self.inner.header, &mutations)
    }

    /// Returns a revision-stable immutable document shared by all readers.
    pub fn shared_document(&self) -> Result<Arc<SessionDocument>, HistoryError> {
        Ok(self.state().shared_document(self.header()))
    }

    pub fn main_branch_snapshot(&self) -> Result<Vec<SessionMutation>, HistoryError> {
        self.state().create_main_branch_snapshot_mutations()
    }

    pub fn sequence(&self) -> u64 {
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

    pub fn append_session_record_to_lane(
        &self,
        entry: SessionEntry,
        lane: &str,
    ) -> Result<SharedSessionRecord, HistoryError> {
        self.append_shared_session_record_to_lane(Arc::new(entry), lane)
    }

    pub fn append_shared_session_record_to_lane(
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

    pub fn append_shared_session_record(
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
        self.append(SessionEntry::Custom(CustomEntry {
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

    pub fn append_shared_batch_records(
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

    pub fn append_normalized_batch_records(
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
    pub fn append_records_batch(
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

    pub fn selected_active_tools(&self) -> Result<Option<Vec<String>>, HistoryError> {
        let latest = self.find_entries_on_branch(&BranchQuery {
            entries: EntryQuery {
                entry_type: Some(SessionEntryType::ActiveToolsChange),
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
    pub fn set_name_with_entry(
        &self,
        name: Option<String>,
    ) -> Result<SharedSessionRecord, HistoryError> {
        self.append_metadata_fact(SessionFact::Name { name }, "session_info")
    }

    pub fn set_label_with_entry(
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
            entry: Arc::new(SessionEntry::Custom(CustomEntry {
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

    /// Stages a fork of this session using the attached backend's
    /// [`SessionJournalBackend::fork_staged`] hook.
    ///
    /// Returns the forked store alongside its [`ForkRollbackGuard`]. Call
    /// [`ForkRollbackGuard::commit`] once the caller has finished preparing and
    /// activating the forked session; dropping the guard earlier rolls back the
    /// staged destination.
    pub fn fork_staged(
        &self,
        header: SessionHeader,
        options: &ForkOptions,
    ) -> Result<(Self, ForkRollbackGuard), HistoryError> {
        let (header, mutations, validation_state) = self.prepare_fork(header, options)?;
        let staged = {
            let backend = self
                .inner
                .backend
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match backend.as_ref() {
                None => None,
                Some(backend) => backend.fork_staged(&header, &mutations)?,
            }
        };
        let (forked_backend, rollback) = match staged {
            Some(StagedSessionFork { backend, rollback }) => (Some(backend), rollback),
            None => (None, ForkRollbackGuard::noop()),
        };
        let storage_key = forked_backend.as_ref().and_then(|b| b.storage_key());
        let session_file = forked_backend
            .as_ref()
            .and_then(|b| b.session_file().map(Path::to_path_buf));
        let modified_at = match forked_backend.as_ref() {
            Some(backend) => backend
                .modified_at_ms()?
                .unwrap_or(header.created_at as f64),
            None => header.created_at as f64,
        };
        Ok((
            Self::from_parts(
                storage_key,
                session_file,
                header,
                validation_state,
                modified_at,
                forked_backend,
            ),
            rollback,
        ))
    }

    /// Forks this session and immediately commits the backend's staged target.
    pub fn fork(&self, header: SessionHeader, options: &ForkOptions) -> Result<Self, HistoryError> {
        let (store, rollback) = self.fork_staged(header, options)?;
        rollback.commit();
        Ok(store)
    }

    /// Forks this session into an explicit caller-created persistence backend.
    pub fn fork_into<F>(
        &self,
        header: SessionHeader,
        options: &ForkOptions,
        create_backend: F,
    ) -> Result<Self, HistoryError>
    where
        F: FnOnce(
            &SessionHeader,
            &[SessionMutation],
        ) -> Result<Option<Box<dyn SessionJournalBackend>>, HistoryError>,
    {
        let (header, mutations, validation_state) = self.prepare_fork(header, options)?;
        let forked_backend = create_backend(&header, &mutations)?;
        let storage_key = forked_backend.as_ref().and_then(|b| b.storage_key());
        let session_file = forked_backend
            .as_ref()
            .and_then(|b| b.session_file().map(Path::to_path_buf));
        let modified_at = match forked_backend.as_ref() {
            Some(backend) => backend
                .modified_at_ms()?
                .unwrap_or(header.created_at as f64),
            None => header.created_at as f64,
        };
        Ok(Self::from_parts(
            storage_key,
            session_file,
            header,
            validation_state,
            modified_at,
            forked_backend,
        ))
    }

    fn prepare_fork(
        &self,
        mut header: SessionHeader,
        options: &ForkOptions,
    ) -> Result<(SessionHeader, Vec<SessionMutation>, SessionState), HistoryError> {
        if let Some(tools) = self.inner.header.initial_active_tools()? {
            header.set_initial_active_tools(tools)?;
        }
        validate_header(&header)?;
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
        Ok((header, mutations, validation_state))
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
        backend.append_mutations(mutations)
    }
}

#[cfg(test)]
mod tests {
    use pi_core::{Message, UserMessage};

    use super::*;
    use crate::{EntryOrder, HeaderKind, InMemorySessionRepository, SessionRepository};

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

    #[test]
    fn record_batches_validate_ids_and_open_operations_before_persisting() {
        use crate::{OperationIntent, OperationOutcome};

        let repo = InMemorySessionRepository::new();
        let store = repo.create_store(header()).unwrap();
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
        assert!(matches!(
            store.append_records_batch([started("same"), started("same")]),
            Err(HistoryError::AlreadyExists(_))
        ));
        assert!(matches!(
            store.append_records_batch([started("first"), started("second")]),
            Err(HistoryError::Storage(_))
        ));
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
        assert_eq!(repo.read_document("session").unwrap().records, records);
    }

    #[test]
    fn concurrent_ordinary_batches_timestamp_in_parent_sequence_order() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicI64, Ordering};

        let store = SessionStore::ephemeral(header()).unwrap();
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
        assert!(parent.timestamp_ms <= child.timestamp_ms);
    }

    #[test]
    fn bounded_branch_queries_preserve_direction_filters_and_stop_conditions() {
        let store = SessionStore::ephemeral(header()).unwrap();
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
    fn shared_document_is_stable_until_the_next_mutation() {
        let log = SessionStore::ephemeral(header()).unwrap();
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
    fn shared_document_matches_owned_document_and_jsonl_roundtrip() {
        use crate::{SessionUsage, UsageAttribution, UsageRecord};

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
            let repo = InMemorySessionRepository::new();
            let spec = repo.create_backend_spec("session").unwrap();
            let log = SessionStore::with_backend(header(), spec.build().unwrap()).unwrap();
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
            let reopened = repo.open("session").unwrap().load().unwrap();
            assert_same(&current, &reopened);

            let jsonl = log.encode_jsonl().unwrap();
            let decoded = crate::decode_jsonl_bytes(Arc::from(jsonl.into_bytes())).unwrap();
            assert_same(&current, &decoded.into_document());
        }
    }

    #[test]
    fn shared_document_refresh_does_not_modify_weakly_retained_snapshots() {
        let log = SessionStore::ephemeral(header()).unwrap();
        let previous = Arc::downgrade(&log.shared_document().unwrap());

        log.append_message(Message::User(UserMessage::text("next", 1)))
            .unwrap();
        let current = log.shared_document().unwrap();

        assert_eq!(current.messages().len(), 1);
        assert!(previous.upgrade().is_none());
    }

    #[test]
    fn indexed_branch_and_context_match_document_without_materializing_it() {
        let log = SessionStore::ephemeral(header()).unwrap();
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
    fn codec_rejects_optional_nulls_and_missing_required_nullables() {
        let invalid_header = serde_json::json!({
            "kind": "header",
            "version": 4,
            "id": "invalid-header",
            "createdAt": 1,
            "cwd": "/project",
            "parentSessionId": null
        });
        assert!(matches!(
            crate::decode_jsonl_bytes(Arc::from(format!("{invalid_header}\n").into_bytes())),
            Err(HistoryError::InvalidJson { .. })
        ));

        let valid_header = serde_json::to_string(&header()).unwrap();
        let invalid_fact = serde_json::json!({
            "kind": "fact",
            "seq": 1,
            "fact": "name",
            "name": null
        });
        assert!(matches!(
            crate::decode_jsonl_bytes(Arc::from(
                format!("{valid_header}\n{invalid_fact}\n").into_bytes()
            )),
            Err(HistoryError::InvalidJson { .. })
        ));

        for mutation in [
            serde_json::json!({
                "kind": "entry",
                "seq": 1,
                "id": "entry",
                "timestamp": 1,
                "type": "message",
                "message": {"role": "user", "content": "hello", "timestamp": 1}
            }),
            serde_json::json!({
                "kind": "lane",
                "seq": 1,
                "lane": "review"
            }),
        ] {
            assert!(matches!(
                crate::decode_jsonl_bytes(Arc::from(
                    format!("{valid_header}\n{mutation}\n").into_bytes()
                )),
                Err(HistoryError::InvalidJson { .. })
            ));
        }
    }

    #[test]
    fn parallel_replay_codec_preserves_order_and_detects_torn_tail() {
        let log = SessionStore::ephemeral(header()).unwrap();
        let payload = "x".repeat(512);
        log.append_batch((0..2_048).map(|index| {
            message_entry(Message::User(UserMessage::text(
                format!("{index}:{payload}"),
                index,
            )))
        }))
        .unwrap();
        let mut bytes = log.encode_jsonl().unwrap().into_bytes();
        let valid_len = bytes.len();
        bytes.extend_from_slice(br#"{"kind":"entry"#);

        let decoded = crate::decode_jsonl_bytes(Arc::from(bytes)).unwrap();
        assert_eq!(
            decoded.tail_repair,
            crate::JsonlTailRepair::TruncateTo(valid_len)
        );
        let store = SessionStore::from_decoded(decoded, 1.0, None).unwrap();
        let entries = store.branch_entries().unwrap();
        assert_eq!(entries.len(), 2_048);
    }
}
