//! Acquisition options for managed sessions.
use std::path::PathBuf;
use std::sync::Arc;

use crate::{HistoryError, SessionGenerationOverlay, SessionJournalBackend, SessionStore};

/// Factory producing a fresh [`SessionJournalBackend`] for a newly created session.
pub type SessionBackendFactory =
    Arc<dyn Fn() -> Result<Box<dyn SessionJournalBackend>, HistoryError> + Send + Sync>;

/// Persistence target for a newly created session.
///
/// By default ([`Self::Ephemeral`]), sessions run purely in memory without requiring a
/// filesystem path or toggling a disk/memory boolean.
#[derive(Clone, Default)]
pub enum SessionPersistenceConfig {
    /// Pure programmable session: history lives in memory with no file path or disk I/O.
    #[default]
    Ephemeral,
    /// Non-persistent session that retains a logical route path (used by CLI `--no-session`).
    EphemeralAt(PathBuf),
    /// Deferred Pi v4 `.jsonl` file that materializes on the first user or assistant message.
    Jsonl(PathBuf),
    /// Caller-supplied custom persistence backend (e.g. Postgres, Redis, or object storage).
    Custom(SessionBackendFactory),
}

impl std::fmt::Debug for SessionPersistenceConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ephemeral => formatter.write_str("Ephemeral"),
            Self::EphemeralAt(path) => formatter.debug_tuple("EphemeralAt").field(path).finish(),
            Self::Jsonl(path) => formatter.debug_tuple("Jsonl").field(path).finish(),
            Self::Custom(_) => formatter.write_str("Custom(..)"),
        }
    }
}

/// Configuration for creating a new managed session.
#[derive(Debug, Clone)]
pub struct CreateSessionOptions {
    pub workspace: pi_core::WorkspaceSpec,
    pub persistence: SessionPersistenceConfig,
    pub session_id: Option<String>,
    pub metadata: Option<serde_json::Map<String, serde_json::Value>>,
    /// Transient factories rebuilt on every generation of the returned handle.
    pub generation_overlay: SessionGenerationOverlay,
}

impl Default for CreateSessionOptions {
    fn default() -> Self {
        Self::ephemeral()
    }
}

impl CreateSessionOptions {
    /// Creates a pure ephemeral session with a virtual workspace and no filesystem paths.
    pub fn ephemeral() -> Self {
        Self {
            workspace: pi_core::WorkspaceSpec::virtual_root(),
            persistence: SessionPersistenceConfig::Ephemeral,
            session_id: None,
            metadata: None,
            generation_overlay: SessionGenerationOverlay::default(),
        }
    }

    /// Creates a session backed by a custom [`SessionJournalBackend`] factory without local paths.
    pub fn with_backend<F, B>(factory: F) -> Self
    where
        F: Fn() -> Result<B, HistoryError> + Send + Sync + 'static,
        B: SessionJournalBackend + 'static,
    {
        Self {
            workspace: pi_core::WorkspaceSpec::virtual_root(),
            persistence: SessionPersistenceConfig::Custom(Arc::new(move || {
                factory().map(|backend| Box::new(backend) as Box<dyn SessionJournalBackend>)
            })),
            session_id: None,
            metadata: None,
            generation_overlay: SessionGenerationOverlay::default(),
        }
    }

    /// Creates a session at `cwd` backed by a deferred Pi v4 `.jsonl` file at `path`.
    pub fn new(cwd: impl Into<PathBuf>, path: impl Into<PathBuf>) -> Self {
        Self {
            workspace: pi_core::WorkspaceSpec::from_cwd(cwd),
            persistence: SessionPersistenceConfig::Jsonl(path.into()),
            session_id: None,
            metadata: None,
            generation_overlay: SessionGenerationOverlay::default(),
        }
    }

    pub fn with_workspace(mut self, workspace: pi_core::WorkspaceSpec) -> Self {
        self.workspace = workspace;
        self
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.workspace = pi_core::WorkspaceSpec::from_cwd(cwd);
        self
    }

    pub fn with_jsonl_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.persistence = SessionPersistenceConfig::Jsonl(path.into());
        self
    }

    /// Suppresses external persistence while preserving any logical route path.
    pub fn without_persistence(mut self) -> Self {
        self.persistence = match self.persistence {
            SessionPersistenceConfig::Jsonl(path) | SessionPersistenceConfig::EphemeralAt(path) => {
                SessionPersistenceConfig::EphemeralAt(path)
            }
            SessionPersistenceConfig::Ephemeral | SessionPersistenceConfig::Custom(_) => {
                SessionPersistenceConfig::Ephemeral
            }
        };
        self
    }

    pub fn with_persistence(self, persistent: bool) -> Self {
        if persistent {
            self
        } else {
            self.without_persistence()
        }
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    pub fn with_optional_session_id(mut self, session_id: Option<String>) -> Self {
        self.session_id = session_id;
        self
    }

    pub fn with_metadata(mut self, metadata: serde_json::Map<String, serde_json::Value>) -> Self {
        self.metadata = Some(metadata);
        self
    }

    pub fn with_overlay(mut self, overlay: SessionGenerationOverlay) -> Self {
        self.generation_overlay = overlay;
        self
    }
}

/// A saved path or a history store the caller has already prepared and validated.
/// Passing a store avoids parsing its JSONL file a second time.
#[derive(Debug, Clone)]
pub enum SessionSource {
    Path(PathBuf),
    Store(SessionStore),
}

impl<P: Into<PathBuf>> From<P> for SessionSource {
    fn from(path: P) -> Self {
        Self::Path(path.into())
    }
}

/// Transient additions used when opening a managed session.
#[derive(Debug, Clone, Default)]
pub struct OpenSessionOptions {
    pub generation_overlay: SessionGenerationOverlay,
}
