//! Session generation contracts, overlays, and new-session target allocation.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{Environment, ModelSelection};
use pi_plugin::Plugin;
use pi_runtime::{PiRuntime, PiRuntimeBuilder};
use serde_json::{Map, Value, value::RawValue};

use super::LiveRuntimeScopeId;
use super::options::{SessionBackendFactory, SessionPersistenceConfig};
use crate::runtime::RestoredSessionConfiguration;
use crate::{
    AgentSession, AgentSessionInitialState, AgentSessionOptions, PiSession, SessionError,
    SessionHeader, SessionStartReason,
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
    /// Live ownership scope, independent of journal path and session ID. Only
    /// reload/automatic refresh reuse it; other replacements prepare a fresh scope.
    pub runtime_scope: LiveRuntimeScopeId,
    pub session_path: PathBuf,
    pub reason: SessionStartReason,
    pub generation_overlay: SessionGenerationOverlay,
    /// Complete initial state for a fresh runtime. Product factories must
    /// validate any product-specific policy; `SessionSlot` applies it
    /// before constructing the session so persistence and provider state agree.
    pub initial_state: Option<AgentSessionInitialState>,
    /// Settled selection restored from the current conversation when the
    /// generation is being rebuilt for reload. Product policy may use this to
    /// avoid reapplying startup-only model arguments.
    pub reload_model: Option<ModelSelection>,
    /// Tool names registered in the live generation being reloaded, including
    /// inactive tools. Product policy may enable newly available tools without
    /// re-enabling tools the user deselected. Absent for other transitions.
    pub reload_registered_tools: Option<Vec<String>>,
    /// Read-only projection of an existing journal after accepted recovery writes.
    /// Present for every existing journal, including those without configuration entries.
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
    EphemeralAt(PathBuf),
    Jsonl(PathBuf),
    Custom(Option<SessionBackendFactory>),
}

impl std::fmt::Debug for SessionPersistenceSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ephemeral => formatter.write_str("Ephemeral"),
            Self::EphemeralAt(path) => formatter.debug_tuple("EphemeralAt").field(path).finish(),
            Self::Jsonl(path) => formatter.debug_tuple("Jsonl").field(path).finish(),
            Self::Custom(factory) => formatter
                .debug_tuple("Custom")
                .field(&factory.is_some())
                .finish(),
        }
    }
}

/// Request passed to [`SessionGenerationFactory::allocate_new_session`] when a
/// live session transitions to a fresh session via [`PiSession::new_session`].
#[derive(Debug, Clone)]
pub struct NewSessionAllocationRequest<'a> {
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
    pub(crate) fn route_path(&self) -> Option<&Path> {
        match &self.persistence {
            SessionPersistenceConfig::Jsonl(path) | SessionPersistenceConfig::EphemeralAt(path) => {
                (!path.as_os_str().is_empty()).then_some(path.as_path())
            }
            SessionPersistenceConfig::Ephemeral | SessionPersistenceConfig::Custom(_) => None,
        }
    }
}

/// Product state that commits atomically with a prepared session generation.
///
/// Implementations should own rollback-on-drop guards as the cancellation
/// fallback. `rollback` is called when session construction returns an error
/// so adapters can preserve any more specific rollback diagnostics.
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

    /// Binds generation-scoped capabilities after the session is constructed
    /// and before its `session_start` hooks run.
    pub fn bind_session(
        mut self,
        binding: impl FnOnce(Arc<AgentSession>) + Send + 'static,
    ) -> Self {
        self.session_bindings.push(Box::new(binding));
        self
    }

    /// Stages generation-external state for the same activation transaction.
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
    ///
    /// The default implementation preserves the current persistence kind
    /// (ephemeral, custom backend factory, or sibling `.jsonl` path), merges any
    /// requested metadata onto the current header metadata (clearing any stale
    /// `pi.coding-agent.parentSession`), and carries forward `current_header.extra`.
    async fn allocate_new_session(
        &self,
        request: NewSessionAllocationRequest<'_>,
    ) -> Result<AllocatedSessionTarget, SessionError> {
        default_allocate_new_session(request)
    }

    /// Observe a stable frontend handle after the multi-session manager has
    /// registered it and after each replacement has been published. Product
    /// adapters use this lifecycle seam to rebind outer capabilities without
    /// requiring callers to perform a second setup step.
    fn session_registered(&self, _session: &PiSession) {}
}

/// Default domain-neutral allocation strategy used by
/// [`SessionGenerationFactory::allocate_new_session`].
pub fn default_allocate_new_session(
    request: NewSessionAllocationRequest<'_>,
) -> Result<AllocatedSessionTarget, SessionError> {
    let persistence = match request.current_persistence {
        SessionPersistenceSnapshot::Ephemeral => SessionPersistenceConfig::Ephemeral,
        SessionPersistenceSnapshot::EphemeralAt(path) => {
            SessionPersistenceConfig::EphemeralAt(sibling_session_path(&path))
        }
        SessionPersistenceSnapshot::Jsonl(path) => {
            SessionPersistenceConfig::Jsonl(sibling_session_path(&path))
        }
        SessionPersistenceSnapshot::Custom(Some(factory)) => {
            SessionPersistenceConfig::Custom(factory)
        }
        SessionPersistenceSnapshot::Custom(None) => SessionPersistenceConfig::Ephemeral,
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
        session_id: None,
        metadata,
        wire_fields: request.current_header.extra.clone(),
    })
}

fn sibling_session_path(current: &Path) -> PathBuf {
    let filename = format!("{}.jsonl", uuid::Uuid::now_v7());
    match current.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(filename),
        _ => PathBuf::from(filename),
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
