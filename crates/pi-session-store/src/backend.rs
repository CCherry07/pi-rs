//! Backend contracts for persisting, loading, forking, and isolating Pi v4 sessions.

use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::{HistoryError, SessionHeader, SessionMutation, SessionStore};

/// Factory producing a fresh [`SessionJournalBackend`] for a newly created session.
pub type SessionBackendFactory =
    Arc<dyn Fn() -> Result<Box<dyn SessionJournalBackend>, HistoryError> + Send + Sync>;

/// Lazy specification for attaching a persistence backend to a new session.
///
/// Carrying optional [`Self::storage_key`] and [`Self::session_file`] alongside the
/// constructor lets session managers deduplicate active targets and report lifecycle
/// event metadata before constructing or materializing external storage.
#[derive(Clone)]
pub struct SessionBackendSpec {
    factory: SessionBackendFactory,
    storage_key: Option<String>,
    session_file: Option<PathBuf>,
}

impl std::fmt::Debug for SessionBackendSpec {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionBackendSpec")
            .field("storage_key", &self.storage_key)
            .field("session_file", &self.session_file)
            .finish()
    }
}

impl SessionBackendSpec {
    pub fn new<F, B>(factory: F) -> Self
    where
        F: Fn() -> Result<B, HistoryError> + Send + Sync + 'static,
        B: SessionJournalBackend + 'static,
    {
        Self::from_factory(Arc::new(move || {
            factory().map(|backend| Box::new(backend) as Box<dyn SessionJournalBackend>)
        }))
    }

    pub fn from_factory(factory: SessionBackendFactory) -> Self {
        Self {
            factory,
            storage_key: None,
            session_file: None,
        }
    }

    pub fn with_storage_key(mut self, key: impl Into<String>) -> Self {
        self.storage_key = Some(key.into());
        self
    }

    pub fn with_session_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.session_file = Some(path.into());
        self
    }

    pub fn storage_key(&self) -> Option<&str> {
        self.storage_key.as_deref()
    }

    pub fn session_file(&self) -> Option<&Path> {
        self.session_file.as_deref()
    }

    pub fn factory(&self) -> &SessionBackendFactory {
        &self.factory
    }

    pub fn build(&self) -> Result<Box<dyn SessionJournalBackend>, HistoryError> {
        (self.factory)()
    }
}

/// Persisted header and mutation log loaded by [`SessionJournalBackend::load`].
#[derive(Debug, Clone)]
pub struct LoadedSessionJournal {
    pub header: SessionHeader,
    pub mutations: Vec<SessionMutation>,
    pub modified_at_ms: Option<f64>,
}

/// Guard owning cleanup of a staged fork destination until publication commits.
///
/// Dropping the guard without calling [`Self::commit`] invokes the backend's
/// rollback callback (for example deleting a staged file or database row).
pub struct ForkRollbackGuard {
    on_rollback: Option<Box<dyn FnOnce() + Send>>,
}

impl std::fmt::Debug for ForkRollbackGuard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ForkRollbackGuard")
            .field("armed", &self.on_rollback.is_some())
            .finish()
    }
}

impl ForkRollbackGuard {
    pub fn noop() -> Self {
        Self { on_rollback: None }
    }

    pub fn new(on_rollback: impl FnOnce() + Send + 'static) -> Self {
        Self {
            on_rollback: Some(Box::new(on_rollback)),
        }
    }

    pub fn commit(mut self) {
        self.on_rollback = None;
    }
}

impl Drop for ForkRollbackGuard {
    fn drop(&mut self) {
        if let Some(on_rollback) = self.on_rollback.take() {
            on_rollback();
        }
    }
}

/// Result of [`SessionJournalBackend::fork_staged`].
pub struct StagedSessionFork {
    pub backend: Box<dyn SessionJournalBackend>,
    pub rollback: ForkRollbackGuard,
}

/// Durable storage backend for one Pi v4 session journal.
///
/// When [`SessionStore`] is constructed without a backend (`SessionStore::ephemeral`),
/// history lives purely in memory with zero external I/O. Hosts that persist sessions
/// (such as Coding's local `.jsonl` files, SQLite, Postgres, Redis, S3, or an in-memory
/// repository) attach an implementation of this trait.
pub trait SessionJournalBackend: Send {
    /// Appends newly committed v4 mutations to the backend.
    ///
    /// Structured backends (SQLite, Postgres, in-memory) persist the typed mutations
    /// directly without JSONL encoding; line-oriented backends encode each mutation
    /// with [`crate::encode_mutation_line`].
    fn append_mutations(&mut self, mutations: &[SessionMutation]) -> Result<(), HistoryError>;

    /// Flushes deferred state on the first user or assistant turn (`materialize`).
    /// Returns `Ok(true)` when this call newly materialized external storage.
    fn materialize(&mut self, header: &SessionHeader) -> Result<bool, HistoryError> {
        let _ = header;
        Ok(false)
    }

    /// Whether [`Self::materialize`] has already materialized external storage
    /// (or the backend was opened already materialized).
    fn is_materialized(&self) -> bool {
        true
    }

    /// Loads the persisted header and mutation log so [`SessionStore::open_backend`]
    /// can rehydrate an existing session from this backend.
    fn load(&mut self) -> Result<LoadedSessionJournal, HistoryError> {
        Err(HistoryError::Storage(
            "session backend does not support loading existing history".to_string(),
        ))
    }

    /// Canonical storage key used for active-session deduplication (for example a
    /// canonicalized file path, `"sqlite://sessions/<id>"`, or `"memory://<id>"`).
    fn storage_key(&self) -> Option<String> {
        self.session_file()
            .map(|path| path.to_string_lossy().into_owned())
    }

    /// Optional local filesystem path for file-backed journals (used by Pi
    /// lifecycle events and file-oriented frontends).
    fn session_file(&self) -> Option<&Path> {
        None
    }

    /// Optional modified timestamp (`ms` since UNIX epoch) reported in summary queries.
    fn modified_at_ms(&self) -> Result<Option<f64>, HistoryError> {
        Ok(None)
    }

    /// Stages a forked persistent backend when `/fork` or `/clone` branches this session.
    ///
    /// Non-persistent or fork-agnostic backends return `Ok(None)` to fork into an
    /// ephemeral in-memory store. Persistent backends return `Ok(Some(StagedSessionFork))`
    /// whose rollback guard cleans up the staged target if generation preparation fails.
    fn fork_staged(
        &self,
        header: &SessionHeader,
        mutations: &[SessionMutation],
    ) -> Result<Option<StagedSessionFork>, HistoryError> {
        let _ = (header, mutations);
        Ok(None)
    }

    /// Allocates a lazy sibling backend specification for a fresh session created via
    /// `/new` when the session factory delegates to the current storage engine.
    fn allocate_sibling_backend_spec(
        &self,
        new_session_id: &str,
    ) -> Result<Option<SessionBackendSpec>, HistoryError> {
        let _ = new_session_id;
        Ok(None)
    }

    /// Allocates a lazy backend specification for a persistent isolated child session
    /// (such as a subagent) owned by this session.
    fn spawn_isolated_backend_spec(
        &self,
        child_session_id: &str,
    ) -> Result<Option<SessionBackendSpec>, HistoryError> {
        let _ = child_session_id;
        Ok(None)
    }

    /// Validates that `locator` belongs to this session's isolated-child namespace
    /// and opens the child [`SessionStore`].
    fn open_isolated_child(&self, locator: &str) -> Result<SessionStore, HistoryError> {
        let _ = locator;
        Err(HistoryError::Storage(
            "session backend does not support restoring isolated children".to_string(),
        ))
    }

    /// Normalizes a candidate isolated-child locator into its canonical storage key
    /// after verifying it belongs to this session's isolated-child namespace.
    fn validate_isolated_child_locator(&self, locator: &str) -> Result<String, HistoryError> {
        let _ = locator;
        Err(HistoryError::Storage(
            "session backend does not support restoring isolated children".to_string(),
        ))
    }

    /// Permanently retires open handles before an unpublished staged destination is rolled back.
    fn retire_for_rollback(&mut self) {}

    /// Optional type-erased access for backend-specific extensions (such as file
    /// identity verification during staged JSONL import).
    fn as_any(&self) -> Option<&dyn Any> {
        None
    }

    /// Optional mutable type-erased access for backend-specific extensions or tests.
    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        None
    }
}
