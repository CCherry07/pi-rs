//! Acquisition options for managed sessions.
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;
use serde_json::value::RawValue;

use crate::{
    HistoryError, SessionGenerationOverlay, SessionHeader, SessionJournalBackend, SessionStore,
};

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

/// Configuration for creating or explicitly replacing a managed session.
#[derive(Debug, Clone)]
pub struct CreateSessionOptions {
    pub persistence: SessionPersistenceConfig,
    pub session_id: Option<String>,
    pub parent_session: Option<PathBuf>,
    pub parent_session_id: Option<String>,
    pub parent_reference: Option<String>,
    pub metadata: Option<serde_json::Map<String, serde_json::Value>>,
    /// Preserved top-level wire extension fields written into [`SessionHeader::extra`].
    pub wire_fields: BTreeMap<String, Arc<RawValue>>,
    /// Transient factories rebuilt on every generation of the returned handle.
    pub generation_overlay: SessionGenerationOverlay,
}

impl Default for CreateSessionOptions {
    fn default() -> Self {
        Self::ephemeral()
    }
}

impl CreateSessionOptions {
    /// Creates a pure ephemeral session with no filesystem paths or external persistence.
    pub fn ephemeral() -> Self {
        Self {
            persistence: SessionPersistenceConfig::Ephemeral,
            session_id: None,
            parent_session: None,
            parent_session_id: None,
            parent_reference: None,
            metadata: None,
            wire_fields: BTreeMap::new(),
            generation_overlay: SessionGenerationOverlay::default(),
        }
    }

    /// Creates a session backed by a deferred Pi v4 `.jsonl` file at `path`.
    pub fn jsonl(path: impl Into<PathBuf>) -> Self {
        Self {
            persistence: SessionPersistenceConfig::Jsonl(path.into()),
            ..Self::ephemeral()
        }
    }

    /// Creates a session backed by a caller-supplied [`SessionJournalBackend`] factory.
    pub fn backend<F, B>(factory: F) -> Self
    where
        F: Fn() -> Result<B, HistoryError> + Send + Sync + 'static,
        B: SessionJournalBackend + 'static,
    {
        Self {
            persistence: SessionPersistenceConfig::Custom(Arc::new(move || {
                factory().map(|backend| Box::new(backend) as Box<dyn SessionJournalBackend>)
            })),
            ..Self::ephemeral()
        }
    }

    pub fn jsonl_path(mut self, path: impl Into<PathBuf>) -> Self {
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

    pub fn persistent(self, persistent: bool) -> Self {
        if persistent {
            self
        } else {
            self.without_persistence()
        }
    }

    pub fn session_id(mut self, session_id: impl Into<Option<String>>) -> Self {
        self.session_id = session_id.into();
        self
    }

    pub fn parent_session(mut self, path: impl Into<PathBuf>) -> Self {
        self.parent_session = Some(path.into());
        self
    }

    pub fn parent_session_id(mut self, id: impl Into<String>) -> Self {
        self.parent_session_id = Some(id.into());
        self
    }

    pub fn parent_reference(mut self, reference: impl Into<String>) -> Self {
        self.parent_reference = Some(reference.into());
        self
    }

    pub fn metadata(mut self, metadata: serde_json::Map<String, serde_json::Value>) -> Self {
        self.metadata = Some(metadata);
        self
    }

    pub fn metadata_entry<T: Serialize>(
        mut self,
        key: impl Into<String>,
        value: &T,
    ) -> Result<Self, HistoryError> {
        let encoded = serde_json::to_value(value).map_err(|error| {
            HistoryError::InvalidPayload(format!("invalid session metadata value: {error}"))
        })?;
        self.metadata
            .get_or_insert_with(serde_json::Map::new)
            .insert(key.into(), encoded);
        Ok(self)
    }

    pub fn wire_field<T: Serialize>(
        mut self,
        key: impl Into<String>,
        value: &T,
    ) -> Result<Self, HistoryError> {
        let key = key.into();
        let raw = SessionHeader::encode_wire_field(&key, value)?;
        self.wire_fields.insert(key, raw);
        Ok(self)
    }

    pub fn wire_field_raw(mut self, key: impl Into<String>, value: Arc<RawValue>) -> Self {
        self.wire_fields.insert(key.into(), value);
        self
    }

    pub fn wire_fields(mut self, wire_fields: BTreeMap<String, Arc<RawValue>>) -> Self {
        self.wire_fields = wire_fields;
        self
    }

    pub fn overlay(mut self, overlay: SessionGenerationOverlay) -> Self {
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
