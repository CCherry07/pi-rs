//! Session generation contracts, overlays, and new-session target allocation.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{Environment, ModelSelection};
use pi_plugin::Plugin;
use pi_runtime::{PiRuntime, PiRuntimeBuilder};
use serde_json::{Map, Value, value::RawValue};

use super::LiveRuntimeScopeId;
use super::options::{SessionBackendSpec, SessionPersistenceConfig};
use crate::runtime::RestoredSessionConfiguration;
use crate::{
    AgentSession, AgentSessionInitialState, AgentSessionOptions, PiSession, SessionError,
    SessionHeader, SessionStartReason, SessionStore,
};

type OverlayPluginFactory = Arc<dyn Fn() -> Arc<dyn Plugin> + Send + Sync>;

/// Session-local additions layered onto every product runtime generation.
///
/// The overlay is deliberately transient: it survives new/resume/fork/reload
/// replacements on the live handle, but is never serialized into the v4 log.
#[derive(Clone, Default)]
pub struct SessionGenerationOverlay {
    agent_plugins: Vec<OverlayPluginFactory>,
    execution_origin: pi_plugin::SessionExecutionOrigin,
    allowed_tools: Option<Vec<String>>,
}

impl std::fmt::Debug for SessionGenerationOverlay {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionGenerationOverlay")
            .field("agent_plugins", &self.agent_plugins.len())
            .field("execution_origin", &self.execution_origin)
            .field("allowed_tools", &self.allowed_tools)
            .finish()
    }
}

impl SessionGenerationOverlay {
    pub fn new() -> Self {
        Self::default()
    }

    /// Provenance follows the live handle across replacement and reload, not
    /// the persisted parent-session pointer (a user fork is still user work).
    pub fn with_execution_origin(mut self, origin: pi_plugin::SessionExecutionOrigin) -> Self {
        self.execution_origin = origin;
        self
    }

    pub fn execution_origin(&self) -> pi_plugin::SessionExecutionOrigin {
        self.execution_origin
    }

    /// A tool capability ceiling retained across live generation replacements.
    pub fn with_allowed_tools(mut self, tools: Vec<String>) -> Self {
        self.allowed_tools = Some(tools);
        self
    }

    /// Queries only this overlay's capability ceiling, not registry availability
    /// or whether the tool is currently selected. No ceiling allows every name.
    pub fn allows_tool(&self, name: &str) -> bool {
        self.allowed_tools
            .as_ref()
            .is_none_or(|tools| tools.iter().any(|tool| tool == name))
    }

    /// Adds one session-local plugin that is rebuilt for every runtime generation.
    pub fn with_plugin<F>(mut self, plugin: F) -> Self
    where
        F: Fn() -> Arc<dyn Plugin> + Send + Sync + 'static,
    {
        self.agent_plugins.push(Arc::new(plugin));
        self
    }

    /// Applies the opaque session-local additions to a product runtime builder.
    pub fn apply_to(&self, mut builder: PiRuntimeBuilder) -> PiRuntimeBuilder {
        builder = builder.execution_origin(self.execution_origin);
        if let Some(tools) = &self.allowed_tools {
            builder = builder.allowed_tools(tools.clone());
        }
        for plugin in &self.agent_plugins {
            let plugin = Arc::clone(plugin);
            builder = builder
                .try_plugin_arc(move || Ok::<Arc<dyn Plugin>, std::convert::Infallible>(plugin()));
        }
        builder
    }
}

#[derive(Debug, Clone)]
pub struct SessionGenerationRequest {
    /// Live ownership scope, independent of storage key and session ID. Only
    /// reload/automatic refresh reuse it; other replacements prepare a fresh scope.
    pub runtime_scope: LiveRuntimeScopeId,
    /// Canonical storage key of the target session when backed by persistence.
    pub storage_key: Option<String>,
    /// Optional local file path when backed by a file-oriented journal.
    pub session_file: Option<PathBuf>,
    pub reason: SessionStartReason,
    pub generation_overlay: SessionGenerationOverlay,
    /// Complete initial state for a fresh runtime. Product factories must
    /// validate any product-specific policy; `SessionSlot` applies it
    /// before constructing the session so persistence and provider state agree.
    pub initial_state: Option<AgentSessionInitialState>,
    /// Settled selection restored from the current conversation when the
    /// generation is being rebuilt for reload.
    pub reload_model: Option<ModelSelection>,
    /// Tool names registered in the live generation being reloaded, including
    /// inactive tools.
    pub reload_registered_tools: Option<Vec<String>>,
    /// Read-only projection of an existing journal after accepted recovery writes.
    pub restored_configuration: Option<RestoredSessionConfiguration>,
    /// Optional raw JSON object from the target session header's `metadata` field.
    pub header_metadata: Option<Arc<RawValue>>,
    /// Top-level wire extension fields preserved from the target session header
    /// (for example Pi v4 `"cwd"`).
    pub header_wire_fields: BTreeMap<String, Arc<RawValue>>,
}

/// Persistence snapshot of the currently active session passed to
/// [`SessionGenerationFactory::allocate_new_session`].
#[derive(Clone)]
pub enum SessionPersistenceSnapshot {
    Ephemeral,
    Backend(Option<SessionBackendSpec>),
}

impl std::fmt::Debug for SessionPersistenceSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ephemeral => formatter.write_str("Ephemeral"),
            Self::Backend(spec) => formatter.debug_tuple("Backend").field(spec).finish(),
        }
    }
}

/// Request passed to [`SessionGenerationFactory::allocate_new_session`] when a
/// live session transitions to a fresh session via [`PiSession::new_session`].
#[derive(Debug, Clone)]
pub struct NewSessionAllocationRequest<'a> {
    pub current_store: &'a SessionStore,
    pub current_header: &'a SessionHeader,
    pub current_env: &'a Environment,
    pub current_persistence: SessionPersistenceSnapshot,
    pub requested_metadata: Option<&'a Map<String, Value>>,
}

/// Allocated persistence target and header payload returned by
/// [`SessionGenerationFactory::allocate_new_session`].
#[derive(Debug, Clone)]
pub struct AllocatedSessionTarget {
    pub persistence: SessionPersistenceConfig,
    pub session_id: Option<String>,
    pub metadata: Option<Arc<RawValue>>,
    pub wire_fields: BTreeMap<String, Arc<RawValue>>,
}

impl AllocatedSessionTarget {
    pub(crate) fn storage_key(&self) -> Option<&str> {
        self.persistence.storage_key()
    }
}

/// Product state that commits atomically with a prepared session generation.
pub trait SessionGenerationActivation: Send {
    fn commit(self: Box<Self>);

    fn rollback(self: Box<Self>, error: SessionError) -> SessionError {
        error
    }
}

pub(super) type SessionGenerationBinding = Box<dyn FnOnce(Arc<AgentSession>) + Send>;

/// A complete runtime and session-plugin generation that has not yet been
/// bound to storage or activated.
#[must_use = "prepared generations must be bound to a session or dropped to roll back staged state"]
pub struct PreparedSessionGeneration {
    pub(super) runtime: PiRuntime,
    pub(super) options: AgentSessionOptions,
    pub(super) session_bindings: Vec<SessionGenerationBinding>,
    pub(super) activations: Vec<Box<dyn SessionGenerationActivation>>,
}

impl PreparedSessionGeneration {
    pub fn new(runtime: PiRuntime, options: AgentSessionOptions) -> Self {
        Self {
            runtime,
            options,
            session_bindings: Vec::new(),
            activations: Vec::new(),
        }
    }

    pub fn bind_session(
        mut self,
        binding: impl FnOnce(Arc<AgentSession>) + Send + 'static,
    ) -> Self {
        self.session_bindings.push(Box::new(binding));
        self
    }

    pub fn with_activation(
        mut self,
        activation: impl SessionGenerationActivation + 'static,
    ) -> Self {
        self.activations.push(Box::new(activation));
        self
    }

    pub(super) fn rollback(
        mut activations: Vec<Box<dyn SessionGenerationActivation>>,
        mut error: SessionError,
    ) -> SessionError {
        while let Some(activation) = activations.pop() {
            error = activation.rollback(error);
        }
        error
    }
}

#[async_trait]
pub trait SessionGenerationFactory: Send + Sync {
    /// Prepare a complete product generation without opening or mutating the
    /// session journal and without emitting `session_start`.
    async fn prepare_generation(
        &self,
        request: SessionGenerationRequest,
    ) -> Result<PreparedSessionGeneration, SessionError>;

    /// Allocate persistence target, header metadata, and top-level wire fields
    /// when transitioning to a fresh session via [`PiSession::new_session`].
    async fn allocate_new_session(
        &self,
        request: NewSessionAllocationRequest<'_>,
    ) -> Result<AllocatedSessionTarget, SessionError> {
        default_allocate_new_session(request)
    }

    /// Opens a persisted session identified by a storage locator (for example a
    /// `.jsonl` file path, SQLite session ID, or in-memory repository key).
    ///
    /// Called by [`crate::MultiSessionManager::open_session`] for locator sources
    /// and by [`PiSession::resume_session`].
    fn open_session_store(&self, locator: &str) -> Result<SessionStore, SessionError> {
        Err(SessionError::Runtime(format!(
            "no session storage opener configured for locator: {locator}"
        )))
    }

    /// Normalizes a storage locator into its canonical active-session deduplication key.
    fn normalize_storage_key(&self, locator: &str) -> String {
        locator.to_string()
    }

    /// Reads the session ID for a parent-session locator without activating a live session.
    fn resolve_parent_session_id(&self, locator: &str) -> Result<String, SessionError> {
        Ok(self.open_session_store(locator)?.id().to_owned())
    }

    /// Observe a stable frontend handle after the multi-session manager has
    /// registered it and after each replacement has been published.
    fn session_registered(&self, _session: &PiSession) {}
}

/// Default domain-neutral allocation strategy used by
/// [`SessionGenerationFactory::allocate_new_session`].
pub fn default_allocate_new_session(
    request: NewSessionAllocationRequest<'_>,
) -> Result<AllocatedSessionTarget, SessionError> {
    let (persistence, session_id) = if request.current_store.is_persistent() {
        let new_id = uuid::Uuid::now_v7().to_string();
        if let Some(spec) = request
            .current_store
            .allocate_sibling_backend_spec(&new_id)?
        {
            (SessionPersistenceConfig::Backend(spec), Some(new_id))
        } else if let SessionPersistenceSnapshot::Backend(Some(spec)) = request.current_persistence
        {
            (SessionPersistenceConfig::Backend(spec), None)
        } else {
            (SessionPersistenceConfig::Ephemeral, None)
        }
    } else {
        (SessionPersistenceConfig::Ephemeral, None)
    };

    let mut metadata = request.current_header.metadata.clone();
    SessionHeader::update_metadata_value::<String>(
        &mut metadata,
        "pi.coding-agent.parentSession",
        None,
    )?;
    if let Some(requested) = request.requested_metadata {
        for (key, value) in requested {
            SessionHeader::update_metadata_value(&mut metadata, key, Some(value))?;
        }
    }

    Ok(AllocatedSessionTarget {
        persistence,
        session_id,
        metadata,
        wire_fields: request.current_header.extra.clone(),
    })
}

/// Composes any [`SessionGenerationFactory`] with a [`crate::SessionRepository`]
/// so locator-based open, resume, storage-key normalization, and parent-session
/// lookup delegate directly to that repository.
#[derive(Debug, Clone)]
pub struct RepositorySessionFactory<R, F> {
    repository: R,
    inner: F,
}

impl<R, F> RepositorySessionFactory<R, F> {
    pub fn new(repository: R, inner: F) -> Self {
        Self { repository, inner }
    }

    pub fn repository(&self) -> &R {
        &self.repository
    }

    pub fn inner(&self) -> &F {
        &self.inner
    }
}

#[async_trait]
impl<R, F> SessionGenerationFactory for RepositorySessionFactory<R, F>
where
    R: crate::SessionRepository + 'static,
    F: SessionGenerationFactory + 'static,
{
    async fn prepare_generation(
        &self,
        request: SessionGenerationRequest,
    ) -> Result<PreparedSessionGeneration, SessionError> {
        self.inner.prepare_generation(request).await
    }

    async fn allocate_new_session(
        &self,
        request: NewSessionAllocationRequest<'_>,
    ) -> Result<AllocatedSessionTarget, SessionError> {
        self.inner.allocate_new_session(request).await
    }

    fn open_session_store(&self, locator: &str) -> Result<SessionStore, SessionError> {
        self.repository.open(locator).map_err(Into::into)
    }

    fn normalize_storage_key(&self, locator: &str) -> String {
        self.repository.normalize_locator(locator)
    }

    fn resolve_parent_session_id(&self, locator: &str) -> Result<String, SessionError> {
        Ok(self.repository.read_document(locator)?.header.id)
    }

    fn session_registered(&self, session: &PiSession) {
        self.inner.session_registered(session);
    }
}

#[async_trait]
impl<F, Fut> SessionGenerationFactory for F
where
    F: Fn(SessionGenerationRequest) -> Fut + Send + Sync,
    Fut: Future<Output = Result<PreparedSessionGeneration, SessionError>> + Send,
{
    async fn prepare_generation(
        &self,
        request: SessionGenerationRequest,
    ) -> Result<PreparedSessionGeneration, SessionError> {
        self(request).await
    }
}
