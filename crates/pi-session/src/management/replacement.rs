//! Atomic session replacement transactions and slot publication.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use pi_core::{AbortHandle, AbortSignal, ModelSelection};
use serde_json::value::RawValue;
use tokio::sync::watch;

use super::LiveRuntimeScopeId;
use super::generation::{
    PreparedSessionGeneration, SessionGenerationFactory, SessionGenerationOverlay,
    SessionGenerationRequest, SessionPersistenceSnapshot,
};
use super::options::SessionPersistenceConfig;
use super::paths::comparable_path;
use crate::runtime::SessionRecoveryPlan;
use crate::{
    AgentSession, AgentSessionInitialState, ForkOptions, ForkPosition, PreparedAgentSession,
    SessionBeforeForkEvent, SessionBeforeSwitchEvent, SessionError, SessionHeader,
    SessionShutdownEvent, SessionShutdownReason, SessionStartEvent, SessionStartReason,
    SessionStore, SessionSwitchReason,
};

#[derive(Debug, Clone)]
pub(crate) enum SessionTarget {
    Create {
        persistence: SessionPersistenceConfig,
        metadata: Option<Arc<RawValue>>,
        wire_fields: BTreeMap<String, Arc<RawValue>>,
        parent_session_id: Option<String>,
        session_id: Option<String>,
    },
    Open {
        source: PathBuf,
    },
    Reuse {
        store: SessionStore,
    },
}

impl SessionTarget {
    pub(crate) fn open(path: impl Into<PathBuf>) -> Self {
        Self::Open {
            source: path.into(),
        }
    }

    pub(crate) fn reuse_store(store: SessionStore) -> Self {
        Self::Reuse { store }
    }

    pub(crate) fn route_path(&self) -> Option<&Path> {
        match self {
            Self::Create {
                persistence:
                    SessionPersistenceConfig::Jsonl(path) | SessionPersistenceConfig::EphemeralAt(path),
                ..
            } => (!path.as_os_str().is_empty()).then_some(path.as_path()),
            Self::Create {
                persistence:
                    SessionPersistenceConfig::Ephemeral | SessionPersistenceConfig::Custom(_),
                ..
            } => None,
            Self::Open { source } => (!source.as_os_str().is_empty()).then_some(source.as_path()),
            Self::Reuse { store } => {
                let path = store.path();
                (!path.as_os_str().is_empty()).then_some(path)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSessionReplacement {
    Replaced,
    Cancelled,
}

struct SessionReplacementEvents {
    start: SessionStartEvent,
    shutdown: SessionShutdownEvent,
}

pub(crate) enum ResolvedSessionTransition {
    New {
        target: SessionTarget,
    },
    Resume {
        path: PathBuf,
        store: Option<SessionStore>,
        publication: Option<Box<dyn pi_plugin::PreparedSessionSwitch>>,
    },
    Fork {
        entry_id: String,
        position: ForkPosition,
    },
    Reload,
    Refresh,
}

/// Owns the replaceable current `AgentSession`.
///
/// Managed replacement is serialized by `MultiSessionManager`. The current
/// agent is first settled, then the factory prepares the next product
/// generation and this module binds it to the target journal. A preparation
/// failure leaves the current session active. A successful transition emits
/// old `session_shutdown`, then new `session_start`, then publishes the new
/// handle to subscribers.
#[derive(Clone)]
pub(crate) struct SessionSlot {
    current: watch::Sender<Arc<AgentSession>>,
    runtime_scope: Arc<std::sync::Mutex<LiveRuntimeScopeId>>,
    persistence: Arc<std::sync::Mutex<SessionPersistenceSnapshot>>,
    state: Arc<SessionSlotState>,
    factory: Arc<dyn SessionGenerationFactory>,
    generation_overlay: SessionGenerationOverlay,
}

#[derive(Default)]
pub(super) struct SessionSlotState {
    pub(super) epoch: AtomicU64,
    submission_abort_epoch: Arc<AtomicU64>,
    pub(super) closed: AtomicBool,
    replacement: std::sync::Mutex<ReplacementCancellationState>,
}

#[derive(Default)]
struct ReplacementCancellationState {
    closing: bool,
    sequence: u64,
    active: Option<(u64, AbortHandle)>,
}

pub(super) struct ReplacementCancellation {
    state: Arc<SessionSlotState>,
    sequence: u64,
    signal: AbortSignal,
}

impl ReplacementCancellation {
    pub(super) fn signal(&self) -> &AbortSignal {
        &self.signal
    }
}

impl Drop for ReplacementCancellation {
    fn drop(&mut self) {
        let mut replacement = self
            .state
            .replacement
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if replacement
            .active
            .as_ref()
            .is_some_and(|(sequence, _)| *sequence == self.sequence)
        {
            replacement.active = None;
        }
    }
}

struct CloseObservation<'a>(&'a SessionSlot);

impl Drop for CloseObservation<'_> {
    fn drop(&mut self) {
        // Wake observers even when shutdown is cancelled while awaiting a hook.
        self.0.current.send_modify(|_| {
            self.0.state.closed.store(true, Ordering::Release);
        });
    }
}

enum ResolvedSessionTarget {
    Create {
        persistence: SessionPersistenceConfig,
        parent_session_id: Option<String>,
        session_id: Option<String>,
        metadata: Option<Arc<RawValue>>,
        wire_fields: BTreeMap<String, Arc<RawValue>>,
    },
    Existing {
        store: SessionStore,
        recovery: SessionRecoveryPlan,
    },
}

struct PreparedSessionCandidate {
    session: PreparedAgentSession,
    persistence: SessionPersistenceSnapshot,
}

impl PreparedSessionCandidate {
    #[cfg(test)]
    async fn activate(self, event: SessionStartEvent) -> Arc<AgentSession> {
        self.session.activate(event).await
    }
}

fn snapshot_for_persistence(persistence: &SessionPersistenceConfig) -> SessionPersistenceSnapshot {
    match persistence {
        SessionPersistenceConfig::Ephemeral => SessionPersistenceSnapshot::Ephemeral,
        SessionPersistenceConfig::EphemeralAt(path) => {
            SessionPersistenceSnapshot::EphemeralAt(path.clone())
        }
        SessionPersistenceConfig::Jsonl(path) => SessionPersistenceSnapshot::Jsonl(path.clone()),
        SessionPersistenceConfig::Custom(factory) => {
            SessionPersistenceSnapshot::Custom(Some(Arc::clone(factory)))
        }
    }
}

fn snapshot_for_existing_store(
    store: &SessionStore,
    prior_custom: Option<&SessionPersistenceSnapshot>,
) -> SessionPersistenceSnapshot {
    let path = store.path();
    if store.is_persistent() {
        if !path.as_os_str().is_empty() {
            SessionPersistenceSnapshot::Jsonl(path.to_path_buf())
        } else if let Some(SessionPersistenceSnapshot::Custom(factory)) = prior_custom {
            SessionPersistenceSnapshot::Custom(factory.clone())
        } else {
            SessionPersistenceSnapshot::Custom(None)
        }
    } else if !path.as_os_str().is_empty() {
        SessionPersistenceSnapshot::EphemeralAt(path.to_path_buf())
    } else {
        SessionPersistenceSnapshot::Ephemeral
    }
}

impl ResolvedSessionTarget {
    fn resolve(
        target: SessionTarget,
        reason: SessionStartReason,
        generation_overlay: SessionGenerationOverlay,
        initial_state: Option<AgentSessionInitialState>,
        runtime_scope: LiveRuntimeScopeId,
        prior_persistence: Option<&SessionPersistenceSnapshot>,
    ) -> Result<(Self, SessionGenerationRequest, SessionPersistenceSnapshot), SessionError> {
        if initial_state.is_some() && !matches!(&target, SessionTarget::Create { .. }) {
            return Err(SessionError::Runtime(
                "initial runtime state is valid only for a fresh session".to_string(),
            ));
        }
        match target {
            SessionTarget::Create {
                persistence,
                metadata,
                wire_fields,
                parent_session_id,
                session_id,
            } => {
                let snapshot = snapshot_for_persistence(&persistence);
                let session_path = match &persistence {
                    SessionPersistenceConfig::Jsonl(path)
                    | SessionPersistenceConfig::EphemeralAt(path) => path.clone(),
                    SessionPersistenceConfig::Ephemeral | SessionPersistenceConfig::Custom(_) => {
                        PathBuf::new()
                    }
                };
                let request = SessionGenerationRequest {
                    runtime_scope,
                    session_path,
                    reason,
                    generation_overlay,
                    initial_state,
                    reload_model: None,
                    reload_registered_tools: None,
                    restored_configuration: None,
                    header_metadata: metadata.clone(),
                    header_wire_fields: wire_fields.clone(),
                };
                Ok((
                    Self::Create {
                        persistence,
                        parent_session_id,
                        session_id,
                        metadata,
                        wire_fields,
                    },
                    request,
                    snapshot,
                ))
            }
            SessionTarget::Open { source } => {
                let store = SessionStore::open_handle(&source)?;
                Self::resolve_existing(
                    store,
                    reason,
                    generation_overlay,
                    runtime_scope,
                    prior_persistence,
                )
            }
            SessionTarget::Reuse { store } => Self::resolve_existing(
                store,
                reason,
                generation_overlay,
                runtime_scope,
                prior_persistence,
            ),
        }
    }

    fn resolve_existing(
        store: SessionStore,
        reason: SessionStartReason,
        generation_overlay: SessionGenerationOverlay,
        runtime_scope: LiveRuntimeScopeId,
        prior_persistence: Option<&SessionPersistenceSnapshot>,
    ) -> Result<(Self, SessionGenerationRequest, SessionPersistenceSnapshot), SessionError> {
        let reload_model = reload_model(&store, reason)?;
        let recovery = SessionRecoveryPlan::prepare(&store)?;
        let restored_configuration = Some(recovery.configuration(&store)?);
        let header = store.header();
        let snapshot = snapshot_for_existing_store(&store, prior_persistence);
        let request = SessionGenerationRequest {
            runtime_scope,
            session_path: store.path().to_path_buf(),
            reason,
            generation_overlay,
            initial_state: None,
            reload_model,
            reload_registered_tools: None,
            restored_configuration,
            header_metadata: header.metadata,
            header_wire_fields: header.extra,
        };
        Ok((Self::Existing { store, recovery }, request, snapshot))
    }
}

fn reload_model(
    store: &SessionStore,
    reason: SessionStartReason,
) -> Result<Option<ModelSelection>, SessionError> {
    if reason != SessionStartReason::Reload {
        return Ok(None);
    }
    Ok(store
        .context()?
        .model
        .map(|model| ModelSelection::new(model.provider, model.model_id)))
}

impl SessionSlot {
    pub(crate) async fn create_with_overlay_and_initial_state(
        factory: Arc<dyn SessionGenerationFactory>,
        initial_target: SessionTarget,
        generation_overlay: SessionGenerationOverlay,
        initial_state: Option<AgentSessionInitialState>,
        initial_context: Option<crate::history::IsolatedContextSeed>,
    ) -> Result<Self, SessionError> {
        let start_event = SessionStartEvent {
            reason: SessionStartReason::Startup,
            previous_session_file: None,
        };
        let runtime_scope = LiveRuntimeScopeId::new();
        let candidate = Self::prepare_session(
            factory.as_ref(),
            initial_target,
            start_event.reason,
            generation_overlay.clone(),
            initial_state,
            None,
            runtime_scope,
            None,
        )
        .await?;
        let PreparedSessionCandidate {
            session: prepared,
            persistence,
        } = candidate;
        if let Some(seed) = initial_context {
            prepared.session().initialize_isolated_context(seed)?;
        }
        let session = prepared.activate(start_event).await;
        let slot = Self::from_parts(
            session,
            factory,
            generation_overlay,
            runtime_scope,
            persistence,
        );
        Ok(slot)
    }

    fn from_parts(
        session: Arc<AgentSession>,
        factory: Arc<dyn SessionGenerationFactory>,
        generation_overlay: SessionGenerationOverlay,
        runtime_scope: LiveRuntimeScopeId,
        persistence: SessionPersistenceSnapshot,
    ) -> Self {
        let (current, _) = watch::channel(session);
        Self {
            current,
            runtime_scope: Arc::new(std::sync::Mutex::new(runtime_scope)),
            persistence: Arc::new(std::sync::Mutex::new(persistence)),
            state: Arc::default(),
            factory,
            generation_overlay,
        }
    }

    pub(crate) fn session(&self) -> Arc<AgentSession> {
        Arc::clone(&self.current.borrow())
    }

    pub(crate) fn persistence_snapshot(&self) -> SessionPersistenceSnapshot {
        self.persistence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Arc<AgentSession>> {
        self.current.subscribe()
    }

    pub(super) fn observe(&self) -> super::SessionObservation {
        super::SessionObservation::new(self.subscribe(), Arc::clone(&self.state))
    }

    pub(crate) fn submission_abort_epoch(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.state.submission_abort_epoch)
    }

    fn runtime_scope(&self) -> LiveRuntimeScopeId {
        *self
            .runtime_scope
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn begin_managed_replacement(
        &self,
    ) -> Result<ReplacementCancellation, SessionError> {
        let mut replacement = self
            .state
            .replacement
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if replacement.closing || self.state.closed.load(Ordering::Acquire) {
            return Err(SessionError::Closed);
        }
        replacement.sequence = replacement.sequence.saturating_add(1);
        let sequence = replacement.sequence;
        let (abort, signal) = AbortHandle::new();
        replacement.active = Some((sequence, abort));
        Ok(ReplacementCancellation {
            state: Arc::clone(&self.state),
            sequence,
            signal,
        })
    }

    pub(super) fn request_close(&self) {
        let mut replacement = self
            .state
            .replacement
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        replacement.closing = true;
        if let Some((_, abort)) = &replacement.active {
            abort.abort();
        }
    }

    fn publish(
        &self,
        next: Arc<AgentSession>,
        runtime_scope: LiveRuntimeScopeId,
        persistence: SessionPersistenceSnapshot,
    ) {
        // Bind before publication: observers may submit immediately.
        if let Some(owner) = self.session().generation_owner() {
            next.bind_generation_owner(owner);
        }
        self.current.send_modify(|current| {
            // Replacement owns the manager's lifecycle gate. Publish the scope
            // only with the validated session, never while preparing its candidate.
            *self
                .runtime_scope
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = runtime_scope;
            *self
                .persistence
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = persistence;
            *current = next;
            self.state.epoch.fetch_add(1, Ordering::Release);
        });
    }

    pub(crate) async fn transition(
        &self,
        transition: ResolvedSessionTransition,
    ) -> Result<AgentSessionReplacement, SessionError> {
        // MultiSessionManager holds its lifecycle write guard across this
        // entire call. AgentSession::begin_replacement remains the inner gate
        // against live mutations of the captured session.
        let current = self.session();
        if current.is_closed() {
            return Err(SessionError::Closed);
        }
        match transition {
            transition @ (ResolvedSessionTransition::New { .. }
            | ResolvedSessionTransition::Resume { .. }) => {
                self.replace_with_switch(current, transition).await
            }
            ResolvedSessionTransition::Fork { entry_id, position } => {
                self.replace_with_fork(current, entry_id, position).await
            }
            ResolvedSessionTransition::Reload => self.replace_with_reload(current, false).await,
            ResolvedSessionTransition::Refresh => self.replace_with_reload(current, true).await,
        }
    }

    /// Executes the shared Pi switch transaction for new and resume.
    async fn replace_with_switch(
        &self,
        current: Arc<AgentSession>,
        transition: ResolvedSessionTransition,
    ) -> Result<AgentSessionReplacement, SessionError> {
        let before_event = match &transition {
            ResolvedSessionTransition::New { .. } => SessionBeforeSwitchEvent {
                reason: SessionSwitchReason::New,
                target_session_file: None,
            },
            ResolvedSessionTransition::Resume { path, .. } => SessionBeforeSwitchEvent {
                reason: SessionSwitchReason::Resume,
                target_session_file: Some(path.clone()),
            },
            ResolvedSessionTransition::Fork { .. }
            | ResolvedSessionTransition::Reload
            | ResolvedSessionTransition::Refresh => {
                unreachable!("fork and reload have dedicated replacement transactions")
            }
        };
        let before = current
            .plugin_driver()
            .session_before_switch(current.session_dispatch_context(), &before_event)
            .await;
        if before.is_some_and(|result| result.cancel) {
            return Ok(AgentSessionReplacement::Cancelled);
        }

        let previous_session_file = current.store().path().to_path_buf();
        let (target, start_reason, shutdown_reason, target_session_file, publication) =
            match transition {
                ResolvedSessionTransition::New { target } => {
                    let target_session_file = target.route_path().map(Path::to_path_buf);
                    (
                        target,
                        SessionStartReason::New,
                        SessionShutdownReason::New,
                        target_session_file,
                        None,
                    )
                }
                ResolvedSessionTransition::Resume {
                    path,
                    store,
                    publication,
                } => {
                    let target = if let Some(store) = store {
                        SessionTarget::reuse_store(store)
                    } else if !previous_session_file.as_os_str().is_empty()
                        && comparable_path(&previous_session_file) == comparable_path(&path)
                    {
                        SessionTarget::reuse_store(current.store().clone())
                    } else {
                        SessionTarget::open(&path)
                    };
                    (
                        target,
                        SessionStartReason::Resume,
                        SessionShutdownReason::Resume,
                        Some(path),
                        publication,
                    )
                }
                ResolvedSessionTransition::Fork { .. }
                | ResolvedSessionTransition::Reload
                | ResolvedSessionTransition::Refresh => {
                    unreachable!("fork and reload have dedicated replacement transactions")
                }
            };
        self.replace_current(
            current,
            target,
            SessionReplacementEvents {
                start: SessionStartEvent {
                    reason: start_reason,
                    previous_session_file: Some(previous_session_file),
                },
                shutdown: SessionShutdownEvent {
                    reason: shutdown_reason,
                    target_session_file,
                },
            },
            None,
            publication,
            false,
        )
        .await?;
        Ok(AgentSessionReplacement::Replaced)
    }

    /// Forks the current session at a message and atomically switches to the fork.
    /// `Before` is Pi's `/fork` behavior; `At` is `/clone`.
    async fn replace_with_fork(
        &self,
        current: Arc<AgentSession>,
        entry_id: String,
        position: ForkPosition,
    ) -> Result<AgentSessionReplacement, SessionError> {
        let before = current
            .plugin_driver()
            .session_before_fork(
                current.session_dispatch_context(),
                &SessionBeforeForkEvent {
                    entry_id: entry_id.clone(),
                    position,
                },
            )
            .await;
        if before.is_some_and(|result| result.cancel) {
            return Ok(AgentSessionReplacement::Cancelled);
        }

        let _session_transition = current.begin_replacement().await?;
        let source = current.store().header();
        let id = uuid::Uuid::now_v7().to_string();
        let path = current
            .store()
            .path()
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("{id}.jsonl"));
        let mut header = SessionHeader::new(id);
        header.metadata = source.metadata;
        header.extra = source.extra;
        if current.store().is_persistent() {
            let parent = current.store().path().to_string_lossy().into_owned();
            if !parent.is_empty() {
                header.set_metadata_value("pi.coding-agent.parentSession", Some(&parent))?;
            } else {
                header.set_metadata_value::<String>("pi.coding-agent.parentSession", None)?;
            }
        } else {
            header.set_metadata_value::<String>("pi.coding-agent.parentSession", None)?;
        }
        header.parent_session_id = Some(source.id);
        let fork = current.store().fork(
            &path,
            header,
            &ForkOptions::Branch {
                entry_id: Some(entry_id),
                position: Some(position),
            },
        )?;
        let persistent_fork = fork.is_persistent();
        let previous_session_file = current.store().path().to_path_buf();
        let start_event = SessionStartEvent {
            reason: SessionStartReason::Fork,
            previous_session_file: Some(previous_session_file),
        };
        let runtime_scope = LiveRuntimeScopeId::new();
        let prior_persistence = self.persistence_snapshot();
        let candidate = match Self::prepare_session(
            self.factory.as_ref(),
            SessionTarget::reuse_store(fork),
            start_event.reason,
            self.generation_overlay.clone(),
            None,
            None,
            runtime_scope,
            Some(&prior_persistence),
        )
        .await
        {
            Ok(candidate) => candidate,
            Err(error) => {
                if persistent_fork {
                    let _ = std::fs::remove_file(&path);
                }
                return Err(error);
            }
        };
        let PreparedSessionCandidate {
            session: prepared,
            persistence,
        } = candidate;
        current
            .shutdown_with(SessionShutdownEvent {
                reason: SessionShutdownReason::Fork,
                target_session_file: Some(path),
            })
            .await;
        let next = prepared.activate(start_event).await;
        self.publish(next, runtime_scope, persistence);
        Ok(AgentSessionReplacement::Replaced)
    }

    /// Rebuilds the entire current session through the factory. This reloads
    /// runtime, provider, feature, resource, and session plugin generations as
    /// one product-level transition.
    async fn replace_with_reload(
        &self,
        current: Arc<AgentSession>,
        idle_only: bool,
    ) -> Result<AgentSessionReplacement, SessionError> {
        // Both generations refer to the same conversation. Sharing its journal
        // includes final shutdown-hook writes and preserves one mutation sequence,
        // including when the file has already materialized.
        let target = SessionTarget::reuse_store(current.store().clone());
        self.replace_current(
            current,
            target,
            SessionReplacementEvents {
                start: SessionStartEvent {
                    reason: SessionStartReason::Reload,
                    previous_session_file: None,
                },
                shutdown: SessionShutdownEvent {
                    reason: SessionShutdownReason::Reload,
                    target_session_file: None,
                },
            },
            None,
            None,
            idle_only,
        )
        .await?;
        Ok(AgentSessionReplacement::Replaced)
    }

    pub(crate) fn abort(&self) {
        let session = self.session();
        session.abort();
        session.abort_compaction();
        session.abort_shell();
    }

    pub(crate) async fn shutdown(&self) -> Result<(), SessionError> {
        // Close and manager shutdown hold the same lifecycle write guard used
        // by transition, so no separate runtime mutex is needed here.
        let current = self.session();
        let _close = CloseObservation(self);
        if current.is_closed() {
            return Ok(());
        }
        let _transition = current.begin_replacement().await?;
        current.shutdown().await;
        Ok(())
    }

    async fn replace_current(
        &self,
        current: Arc<AgentSession>,
        target: SessionTarget,
        events: SessionReplacementEvents,
        initial_state: Option<AgentSessionInitialState>,
        publication: Option<Box<dyn pi_plugin::PreparedSessionSwitch>>,
        idle_only: bool,
    ) -> Result<(), SessionError> {
        let _session_transition = if idle_only {
            current.begin_idle_replacement()?
        } else {
            current.begin_replacement().await?
        };
        let SessionReplacementEvents { start, shutdown } = events;
        let reload_registered_tools = (start.reason == SessionStartReason::Reload).then(|| {
            current
                .runtime()
                .tool_specs()
                .into_iter()
                .map(|tool| tool.name)
                .collect()
        });
        let runtime_scope = if start.reason == SessionStartReason::Reload {
            self.runtime_scope()
        } else {
            LiveRuntimeScopeId::new()
        };
        let prior_persistence =
            (start.reason == SessionStartReason::Reload).then(|| self.persistence_snapshot());
        let candidate = Self::prepare_session(
            self.factory.as_ref(),
            target,
            start.reason,
            self.generation_overlay.clone(),
            initial_state,
            reload_registered_tools,
            runtime_scope,
            prior_persistence.as_ref(),
        )
        .await?;
        if let Some(publication) = publication.as_deref() {
            publication.validate_publication().map_err(|error| {
                SessionError::Runtime(format!(
                    "prepared session publication validation failed: {error}"
                ))
            })?;
        }
        // Validation is the last fallible step before lifecycle transition.
        // Shutdown closes the current session, while activation commits the
        // candidate generation and emits session_start. The lifecycle APIs
        // expose only forward execution. Directory writers can still replace a
        // validated pathname during those asynchronous hooks, which is the
        // documented portable publication-identity residual.
        let PreparedSessionCandidate {
            session: prepared,
            persistence,
        } = candidate;
        current.shutdown_with(shutdown).await;
        let next = prepared.activate(start).await;
        self.publish(next, runtime_scope, persistence);
        if let Some(publication) = publication {
            publication.commit();
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn prepare_session(
        factory: &dyn SessionGenerationFactory,
        target: SessionTarget,
        reason: SessionStartReason,
        generation_overlay: SessionGenerationOverlay,
        initial_state: Option<AgentSessionInitialState>,
        reload_registered_tools: Option<Vec<String>>,
        runtime_scope: LiveRuntimeScopeId,
        prior_persistence: Option<&SessionPersistenceSnapshot>,
    ) -> Result<PreparedSessionCandidate, SessionError> {
        let (target, mut request, persistence_snapshot) = ResolvedSessionTarget::resolve(
            target,
            reason,
            generation_overlay,
            initial_state.clone(),
            runtime_scope,
            prior_persistence,
        )?;
        request.reload_registered_tools = reload_registered_tools;
        let generation = factory.prepare_generation(request).await?;
        let PreparedSessionGeneration {
            runtime,
            mut options,
            session_bindings,
            activations,
        } = generation;

        if let Some(initial_state) = initial_state
            && let Err(error) = initial_state.apply_to(&runtime)
        {
            return Err(PreparedSessionGeneration::rollback(activations, error));
        }

        let prepared = match target {
            ResolvedSessionTarget::Create {
                persistence,
                parent_session_id,
                session_id,
                metadata,
                wire_fields,
            } => {
                options.parent_session_id = parent_session_id;
                options.session_id = session_id;
                if options.header_metadata.is_none() {
                    options.header_metadata = metadata;
                }
                if options.header_wire_fields.is_empty() {
                    options.header_wire_fields = wire_fields;
                } else {
                    for (key, value) in wire_fields {
                        options.header_wire_fields.entry(key).or_insert(value);
                    }
                }
                AgentSession::prepare_create_with_persistence(runtime, persistence, options)
            }
            ResolvedSessionTarget::Existing { store, recovery } => {
                options.parent_session_id = None;
                options.session_id = None;
                AgentSession::prepare_reuse_with_recovery(runtime, store, options, recovery)
            }
        };
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                return Err(PreparedSessionGeneration::rollback(activations, error));
            }
        };
        prepared.session().mark_managed_candidate();
        let session = prepared.session();
        for binding in session_bindings {
            binding(Arc::clone(&session));
        }
        if activations.is_empty() {
            Ok(PreparedSessionCandidate {
                session: prepared,
                persistence: persistence_snapshot,
            })
        } else {
            Ok(PreparedSessionCandidate {
                session: prepared.with_activation_commit(move || {
                    for activation in activations {
                        activation.commit();
                    }
                }),
                persistence: persistence_snapshot,
            })
        }
    }
}

#[cfg(test)]
mod tests;
