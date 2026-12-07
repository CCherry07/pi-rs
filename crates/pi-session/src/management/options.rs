//! Acquisition options for managed sessions.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use serde_json::value::RawValue;

pub use pi_session_store::{SessionBackendFactory, SessionBackendSpec};

use crate::{
    HistoryError, SessionGenerationOverlay, SessionHeader, SessionJournalBackend, SessionStore,
};

/// Conversion into a session storage locator string (such as a file path,
/// `"sqlite://sessions/1"`, or `"memory://session-1"`).
pub trait IntoSessionLocator {
    fn into_session_locator(self) -> String;
}

impl IntoSessionLocator for String {
    fn into_session_locator(self) -> String {
        self
    }
}

impl IntoSessionLocator for &str {
    fn into_session_locator(self) -> String {
        self.to_string()
    }
}

impl IntoSessionLocator for &String {
    fn into_session_locator(self) -> String {
        self.clone()
    }
}

impl IntoSessionLocator for PathBuf {
    fn into_session_locator(self) -> String {
        self.to_string_lossy().into_owned()
    }
}

impl IntoSessionLocator for &Path {
    fn into_session_locator(self) -> String {
        self.to_string_lossy().into_owned()
    }
}

impl IntoSessionLocator for &PathBuf {
    fn into_session_locator(self) -> String {
        self.to_string_lossy().into_owned()
    }
}

/// Persistence target for a newly created session.
///
/// By default ([`Self::Ephemeral`]), sessions run purely in memory without external
/// storage or filesystem I/O. Hosts attach any [`SessionJournalBackend`] (for example
/// local JSONL via `pi-session-jsonl`, SQLite, Postgres, S3, or [`crate::InMemorySessionRepository`])
/// through [`Self::Backend`].
#[derive(Clone, Default)]
pub enum SessionPersistenceConfig {
    /// Pure programmable session: history lives in memory with zero external I/O.
    #[default]
    Ephemeral,
    /// Caller-supplied persistence backend specification.
    Backend(SessionBackendSpec),
}

impl std::fmt::Debug for SessionPersistenceConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ephemeral => formatter.write_str("Ephemeral"),
            Self::Backend(spec) => formatter.debug_tuple("Backend").field(spec).finish(),
        }
    }
}

impl SessionPersistenceConfig {
    pub fn storage_key(&self) -> Option<&str> {
        match self {
            Self::Ephemeral => None,
            Self::Backend(spec) => spec.storage_key(),
        }
    }

    pub fn session_file(&self) -> Option<&Path> {
        match self {
            Self::Ephemeral => None,
            Self::Backend(spec) => spec.session_file(),
        }
    }
}

/// Configuration for creating or explicitly replacing a managed session.
#[derive(Debug, Clone)]
pub struct CreateSessionOptions {
    pub persistence: SessionPersistenceConfig,
    pub session_id: Option<String>,
    pub parent_locator: Option<String>,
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
    /// Creates a pure ephemeral session with no external persistence or disk I/O.
    pub fn ephemeral() -> Self {
        Self {
            persistence: SessionPersistenceConfig::Ephemeral,
            session_id: None,
            parent_locator: None,
            parent_session_id: None,
            parent_reference: None,
            metadata: None,
            wire_fields: BTreeMap::new(),
            generation_overlay: SessionGenerationOverlay::default(),
        }
    }

    /// Creates a session backed by a caller-supplied [`SessionJournalBackend`] factory.
    pub fn backend<F, B>(factory: F) -> Self
    where
        F: Fn() -> Result<B, HistoryError> + Send + Sync + 'static,
        B: SessionJournalBackend + 'static,
    {
        Self::backend_spec(SessionBackendSpec::new(factory))
    }

    /// Creates a session backed by a [`SessionBackendSpec`].
    pub fn backend_spec(spec: SessionBackendSpec) -> Self {
        Self {
            persistence: SessionPersistenceConfig::Backend(spec),
            ..Self::ephemeral()
        }
    }

    pub fn with_backend_spec(mut self, spec: SessionBackendSpec) -> Self {
        self.persistence = SessionPersistenceConfig::Backend(spec);
        self
    }

    /// Drops any attached persistence backend so the session runs purely in memory.
    pub fn without_persistence(mut self) -> Self {
        self.persistence = SessionPersistenceConfig::Ephemeral;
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

    pub fn parent_locator(mut self, locator: impl IntoSessionLocator) -> Self {
        self.parent_locator = Some(locator.into_session_locator());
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

/// A storage locator or a history store the caller has already prepared and validated.
#[derive(Debug, Clone)]
pub enum SessionSource {
    Locator(String),
    Store(SessionStore),
}

impl From<SessionStore> for SessionSource {
    fn from(store: SessionStore) -> Self {
        Self::Store(store)
    }
}

impl From<String> for SessionSource {
    fn from(locator: String) -> Self {
        Self::Locator(locator)
    }
}

impl From<&str> for SessionSource {
    fn from(locator: &str) -> Self {
        Self::Locator(locator.to_string())
    }
}

impl From<&String> for SessionSource {
    fn from(locator: &String) -> Self {
        Self::Locator(locator.clone())
    }
}

impl From<PathBuf> for SessionSource {
    fn from(path: PathBuf) -> Self {
        Self::Locator(path.to_string_lossy().into_owned())
    }
}

impl From<&Path> for SessionSource {
    fn from(path: &Path) -> Self {
        Self::Locator(path.to_string_lossy().into_owned())
    }
}

impl From<&PathBuf> for SessionSource {
    fn from(path: &PathBuf) -> Self {
        Self::Locator(path.to_string_lossy().into_owned())
    }
}

/// Transient additions used when opening a managed session.
#[derive(Debug, Clone, Default)]
pub struct OpenSessionOptions {
    pub generation_overlay: SessionGenerationOverlay,
}
