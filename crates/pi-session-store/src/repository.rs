//! High-level [`SessionRepository`] abstraction and zero-disk [`InMemorySessionRepository`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::{
    ForkRollbackGuard, HistoryError, LoadedSessionJournal, SESSION_SCHEMA_VERSION,
    SessionBackendSpec, SessionDocument, SessionHeader, SessionJournalBackend, SessionMutation,
    SessionStore, SessionSummary, StagedSessionFork, now_ms,
};

/// High-level persistence repository for discovering, allocating, opening, and
/// deleting sessions across arbitrary storage engines (e.g. SQLite, Postgres,
/// S3, JSONL directories, or in-memory storage).
pub trait SessionRepository: Send + Sync {
    /// Lists persisted sessions known to this repository (newest first when available).
    fn list(&self) -> Result<Vec<SessionSummary>, HistoryError>;

    /// Creates a lazy [`SessionBackendSpec`] for a newly allocated session ID.
    ///
    /// Allocation does not need to materialize storage immediately; backends may
    /// buffer mutations until [`SessionJournalBackend::materialize`] is called.
    fn create_backend_spec(&self, session_id: &str) -> Result<SessionBackendSpec, HistoryError>;

    /// Opens an existing persisted session identified by its storage key or session ID.
    fn open(&self, locator: &str) -> Result<SessionStore, HistoryError>;

    /// Reads an existing session document without modifying storage.
    fn read_document(&self, locator: &str) -> Result<SessionDocument, HistoryError> {
        self.open(locator)?.load()
    }

    /// Normalizes a locator string (such as a bare ID or relative file path)
    /// into the canonical storage key returned by [`SessionJournalBackend::storage_key`].
    fn normalize_locator(&self, locator: &str) -> String {
        locator.to_string()
    }

    /// Deletes a persisted session by its storage key or session ID.
    /// Returns `Ok(true)` if an existing session was removed.
    fn delete(&self, locator: &str) -> Result<bool, HistoryError>;
}

#[derive(Clone)]
struct InMemorySessionRecord {
    storage_key: String,
    header: SessionHeader,
    mutations: Vec<SessionMutation>,
    modified_at_ms: f64,
    isolated_parent_key: Option<String>,
}

#[derive(Default)]
struct InMemoryRepoInner {
    sessions: HashMap<String, InMemorySessionRecord>,
}

/// Complete, zero-disk [`SessionRepository`] storing typed v4 mutations in memory.
///
/// Serves both as a fast programmatic/embedded repository and as the canonical
/// reference implementation for structured database backends (SQLite, Postgres, etc.).
#[derive(Clone, Default)]
pub struct InMemorySessionRepository {
    inner: Arc<Mutex<InMemoryRepoInner>>,
}

impl std::fmt::Debug for InMemorySessionRepository {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sessions
            .len();
        formatter
            .debug_struct("InMemorySessionRepository")
            .field("sessions", &count)
            .finish()
    }
}

impl InMemorySessionRepository {
    pub fn new() -> Self {
        Self::default()
    }

    /// Canonical storage key for a top-level session ID inside this repository.
    pub fn storage_key_for(session_id: &str) -> String {
        format!("memory://{session_id}")
    }

    /// Canonical storage key for an isolated child session under `parent_key`.
    pub fn isolated_storage_key(parent_key: &str, child_session_id: &str) -> String {
        format!("{parent_key}/isolated/{child_session_id}")
    }

    /// Normalizes a caller-provided locator (either `"memory://..."` or bare ID)
    /// into its canonical storage key.
    pub fn normalize_locator(locator: &str) -> String {
        if locator.starts_with("memory://") {
            locator.to_string()
        } else {
            Self::storage_key_for(locator)
        }
    }

    /// Creates and immediately materializes a session store inside this repository.
    pub fn create_store(&self, header: SessionHeader) -> Result<SessionStore, HistoryError> {
        let key = Self::storage_key_for(&header.id);
        let backend = InMemoryJournalBackend::deferred(Arc::clone(&self.inner), key, None);
        let store = SessionStore::with_backend(header, Box::new(backend))?;
        store.materialize()?;
        Ok(store)
    }

    /// Creates a deferred [`SessionBackendSpec`] for an explicit storage key.
    pub fn create_backend_spec_for_key(
        &self,
        storage_key: impl Into<String>,
    ) -> SessionBackendSpec {
        let storage_key = storage_key.into();
        let inner = Arc::clone(&self.inner);
        let key_for_factory = storage_key.clone();
        SessionBackendSpec::new(move || {
            let guard = inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.sessions.contains_key(&key_for_factory) {
                return Err(HistoryError::AlreadyExists(key_for_factory.clone()));
            }
            drop(guard);
            Ok(InMemoryJournalBackend::deferred(
                Arc::clone(&inner),
                key_for_factory.clone(),
                None,
            ))
        })
        .with_storage_key(storage_key)
    }

    fn create_isolated_backend_spec(
        inner: Arc<Mutex<InMemoryRepoInner>>,
        parent_key: String,
        child_session_id: &str,
    ) -> SessionBackendSpec {
        let storage_key = Self::isolated_storage_key(&parent_key, child_session_id);
        let key_for_factory = storage_key.clone();
        SessionBackendSpec::new(move || {
            let guard = inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.sessions.contains_key(&key_for_factory) {
                return Err(HistoryError::AlreadyExists(key_for_factory.clone()));
            }
            drop(guard);
            Ok(InMemoryJournalBackend::deferred(
                Arc::clone(&inner),
                key_for_factory.clone(),
                Some(parent_key.clone()),
            ))
        })
        .with_storage_key(storage_key)
    }
}

impl SessionRepository for InMemorySessionRepository {
    fn list(&self) -> Result<Vec<SessionSummary>, HistoryError> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut summaries = guard
            .sessions
            .values()
            .filter(|record| record.isolated_parent_key.is_none())
            .map(|record| SessionSummary {
                id: record.header.id.clone(),
                created_at: record.header.created_at,
                modified_at: record.modified_at_ms,
                source_format: SESSION_SCHEMA_VERSION,
                storage_key: Some(record.storage_key.clone()),
                session_file: None,
                parent_session_id: record.header.parent_session_id.clone(),
                metadata: record.header.metadata.clone(),
                wire_fields: record.header.extra.clone(),
            })
            .collect::<Vec<_>>();
        summaries.sort_by(|left, right| {
            right
                .modified_at
                .total_cmp(&left.modified_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(summaries)
    }

    fn create_backend_spec(&self, session_id: &str) -> Result<SessionBackendSpec, HistoryError> {
        let storage_key = Self::storage_key_for(session_id);
        Ok(self.create_backend_spec_for_key(storage_key))
    }

    fn open(&self, locator: &str) -> Result<SessionStore, HistoryError> {
        let key = Self::normalize_locator(locator);
        let backend = InMemoryJournalBackend::existing(Arc::clone(&self.inner), key)?;
        SessionStore::open_backend(Box::new(backend))
    }

    fn normalize_locator(&self, locator: &str) -> String {
        Self::normalize_locator(locator)
    }

    fn delete(&self, locator: &str) -> Result<bool, HistoryError> {
        let key = Self::normalize_locator(locator);
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard.sessions.remove(&key).is_some())
    }
}

enum InMemoryBackendState {
    Deferred {
        buffered: Vec<SessionMutation>,
        isolated_parent_key: Option<String>,
    },
    Materialized,
    Retired,
}

struct InMemoryJournalBackend {
    repo: Arc<Mutex<InMemoryRepoInner>>,
    storage_key: String,
    state: InMemoryBackendState,
}

impl InMemoryJournalBackend {
    fn deferred(
        repo: Arc<Mutex<InMemoryRepoInner>>,
        storage_key: String,
        isolated_parent_key: Option<String>,
    ) -> Self {
        Self {
            repo,
            storage_key,
            state: InMemoryBackendState::Deferred {
                buffered: Vec::new(),
                isolated_parent_key,
            },
        }
    }

    fn existing(
        repo: Arc<Mutex<InMemoryRepoInner>>,
        storage_key: String,
    ) -> Result<Self, HistoryError> {
        let guard = repo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.sessions.contains_key(&storage_key) {
            return Err(HistoryError::NotFound(storage_key));
        }
        drop(guard);
        Ok(Self {
            repo,
            storage_key,
            state: InMemoryBackendState::Materialized,
        })
    }
}

impl SessionJournalBackend for InMemoryJournalBackend {
    fn append_mutations(&mut self, mutations: &[SessionMutation]) -> Result<(), HistoryError> {
        match &mut self.state {
            InMemoryBackendState::Deferred { buffered, .. } => {
                buffered.extend(mutations.iter().cloned());
                Ok(())
            }
            InMemoryBackendState::Materialized => {
                let mut guard = self
                    .repo
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(record) = guard.sessions.get_mut(&self.storage_key) else {
                    return Err(HistoryError::NotFound(self.storage_key.clone()));
                };
                record.mutations.extend(mutations.iter().cloned());
                record.modified_at_ms = now_ms() as f64;
                Ok(())
            }
            InMemoryBackendState::Retired => Err(HistoryError::Storage(
                "in-memory session backend is permanently retired".to_string(),
            )),
        }
    }

    fn materialize(&mut self, header: &SessionHeader) -> Result<bool, HistoryError> {
        let InMemoryBackendState::Deferred {
            buffered,
            isolated_parent_key,
        } = &mut self.state
        else {
            return Ok(false);
        };
        let mut guard = self
            .repo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.sessions.contains_key(&self.storage_key) {
            return Err(HistoryError::AlreadyExists(self.storage_key.clone()));
        }
        let mutations = std::mem::take(buffered);
        let isolated_parent_key = isolated_parent_key.take();
        guard.sessions.insert(
            self.storage_key.clone(),
            InMemorySessionRecord {
                storage_key: self.storage_key.clone(),
                header: header.clone(),
                mutations,
                modified_at_ms: now_ms() as f64,
                isolated_parent_key,
            },
        );
        self.state = InMemoryBackendState::Materialized;
        Ok(true)
    }

    fn is_materialized(&self) -> bool {
        matches!(self.state, InMemoryBackendState::Materialized)
    }

    fn load(&mut self) -> Result<LoadedSessionJournal, HistoryError> {
        let guard = self
            .repo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = guard.sessions.get(&self.storage_key) else {
            return Err(HistoryError::NotFound(self.storage_key.clone()));
        };
        Ok(LoadedSessionJournal {
            header: record.header.clone(),
            mutations: record.mutations.clone(),
            modified_at_ms: Some(record.modified_at_ms),
        })
    }

    fn storage_key(&self) -> Option<String> {
        Some(self.storage_key.clone())
    }

    fn modified_at_ms(&self) -> Result<Option<f64>, HistoryError> {
        if !self.is_materialized() {
            return Ok(None);
        }
        let guard = self
            .repo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .sessions
            .get(&self.storage_key)
            .map(|record| record.modified_at_ms))
    }

    fn fork_staged(
        &self,
        header: &SessionHeader,
        mutations: &[SessionMutation],
    ) -> Result<Option<StagedSessionFork>, HistoryError> {
        if !self.is_materialized() {
            return Err(HistoryError::Storage(
                "session has not been saved yet; wait for the first assistant response".to_string(),
            ));
        }
        let target_key = InMemorySessionRepository::storage_key_for(&header.id);
        let mut guard = self
            .repo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.sessions.contains_key(&target_key) {
            return Err(HistoryError::AlreadyExists(target_key));
        }
        guard.sessions.insert(
            target_key.clone(),
            InMemorySessionRecord {
                storage_key: target_key.clone(),
                header: header.clone(),
                mutations: mutations.to_vec(),
                modified_at_ms: now_ms() as f64,
                isolated_parent_key: None,
            },
        );
        drop(guard);

        let rollback_repo = Arc::clone(&self.repo);
        let rollback_key = target_key.clone();
        let rollback = ForkRollbackGuard::new(move || {
            let mut guard = rollback_repo
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.sessions.remove(&rollback_key);
        });
        let backend = Self {
            repo: Arc::clone(&self.repo),
            storage_key: target_key,
            state: InMemoryBackendState::Materialized,
        };
        Ok(Some(StagedSessionFork {
            backend: Box::new(backend),
            rollback,
        }))
    }

    fn allocate_sibling_backend_spec(
        &self,
        new_session_id: &str,
    ) -> Result<Option<SessionBackendSpec>, HistoryError> {
        let repo = InMemorySessionRepository {
            inner: Arc::clone(&self.repo),
        };
        Ok(Some(repo.create_backend_spec(new_session_id)?))
    }

    fn spawn_isolated_backend_spec(
        &self,
        child_session_id: &str,
    ) -> Result<Option<SessionBackendSpec>, HistoryError> {
        Ok(Some(
            InMemorySessionRepository::create_isolated_backend_spec(
                Arc::clone(&self.repo),
                self.storage_key.clone(),
                child_session_id,
            ),
        ))
    }

    fn validate_isolated_child_locator(&self, locator: &str) -> Result<String, HistoryError> {
        let expected_prefix = format!("{}/isolated/", self.storage_key);
        let normalized = if locator.starts_with(&expected_prefix) {
            locator.to_string()
        } else if !locator.contains('/') && !locator.starts_with("memory://") {
            format!("{expected_prefix}{locator}")
        } else {
            return Err(HistoryError::Storage(format!(
                "restored child locator must be directly inside {expected_prefix}"
            )));
        };
        let suffix = normalized
            .strip_prefix(&expected_prefix)
            .expect("prefix checked above");
        if suffix.is_empty() || suffix.contains('/') {
            return Err(HistoryError::Storage(format!(
                "restored child locator must be directly inside {expected_prefix}"
            )));
        }
        Ok(normalized)
    }

    fn open_isolated_child(&self, locator: &str) -> Result<SessionStore, HistoryError> {
        let key = self.validate_isolated_child_locator(locator)?;
        let backend = Self::existing(Arc::clone(&self.repo), key)?;
        SessionStore::open_backend(Box::new(backend))
    }

    fn retire_for_rollback(&mut self) {
        self.state = InMemoryBackendState::Retired;
    }
}

#[cfg(test)]
mod tests {
    use pi_core::{Message, UserMessage};

    use super::*;
    use crate::{ForkOptions, ForkPosition};

    #[test]
    fn in_memory_repository_supports_full_deferred_reopen_fork_and_isolated_lifecycle() {
        let repo = InMemorySessionRepository::new();
        let spec = repo.create_backend_spec("sess-1").unwrap();
        assert_eq!(spec.storage_key(), Some("memory://sess-1"));
        assert!(spec.session_file().is_none());

        let store = SessionStore::with_backend(SessionHeader::new("sess-1"), spec.build().unwrap())
            .unwrap();
        assert!(store.is_persistent());
        assert!(!store.is_materialized());
        let first_id = store
            .append_message(Message::User(UserMessage::text("hello", 1)))
            .unwrap();
        store
            .set_label(&first_id, Some("greeting".to_string()))
            .unwrap();

        // Still deferred until materialized.
        assert!(repo.list().unwrap().is_empty());
        assert!(
            store
                .fork_staged(SessionHeader::new("fork-early"), &ForkOptions::default())
                .is_err()
        );

        // Materialize once; second call is a no-op.
        assert!(store.materialize().unwrap());
        assert!(!store.materialize().unwrap());
        assert_eq!(repo.list().unwrap().len(), 1);

        // Append after materialization and reopen via SessionRepository::open.
        store
            .append_message(Message::User(UserMessage::text("follow-up", 2)))
            .unwrap();
        let reopened = repo.open("sess-1").unwrap();
        assert_eq!(reopened.load().unwrap().messages().len(), 2);
        assert_eq!(reopened.label(&first_id).as_deref(), Some("greeting"));

        // Staged fork rolled back removes the forked entry cleanly.
        let (rolled_back_fork, rollback) = store
            .fork_staged(
                SessionHeader::new("fork-aborted"),
                &ForkOptions::Branch {
                    entry_id: Some(first_id.clone()),
                    position: Some(ForkPosition::At),
                },
            )
            .unwrap();
        assert_eq!(rolled_back_fork.load().unwrap().messages().len(), 1);
        assert!(repo.open("fork-aborted").is_ok());
        drop(rollback);
        assert!(repo.open("fork-aborted").is_err());

        // Committed fork persists and accepts further mutations independently.
        let (committed_fork, rollback) = store
            .fork_staged(
                SessionHeader::new("fork-committed"),
                &ForkOptions::Branch {
                    entry_id: Some(first_id.clone()),
                    position: Some(ForkPosition::At),
                },
            )
            .unwrap();
        rollback.commit();
        committed_fork
            .append_message(Message::User(UserMessage::text("branched", 3)))
            .unwrap();
        assert_eq!(
            repo.open("fork-committed")
                .unwrap()
                .load()
                .unwrap()
                .messages()
                .len(),
            2
        );

        // Isolated child namespace & restore.
        let child_spec = store
            .spawn_isolated_backend_spec("child-1")
            .unwrap()
            .expect("in-memory backend spawns isolated children");
        let child_key = child_spec.storage_key().unwrap().to_string();
        let child_store =
            SessionStore::with_backend(SessionHeader::new("child-1"), child_spec.build().unwrap())
                .unwrap();
        child_store
            .append_message(Message::User(UserMessage::text("subagent task", 4)))
            .unwrap();
        child_store.materialize().unwrap();
        // Isolated children are excluded from top-level list().
        assert_eq!(repo.list().unwrap().len(), 2);
        let restored_child = store.open_isolated_child(&child_key).unwrap();
        assert_eq!(restored_child.load().unwrap().messages().len(), 1);
        assert!(
            store
                .open_isolated_child("memory://other/isolated/child-1")
                .is_err()
        );

        // Delete removes from repository.
        assert!(repo.delete("fork-committed").unwrap());
        assert!(!repo.delete("fork-committed").unwrap());
        assert_eq!(repo.list().unwrap().len(), 1);
    }
}
