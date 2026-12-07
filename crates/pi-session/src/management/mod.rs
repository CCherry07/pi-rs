//! Managed session ownership, replacement and child lifetime.
mod generation;
mod observation;
mod options;
mod replacement;
mod runtime_scope;
mod session;
pub use generation::{
    AllocatedSessionTarget, NewSessionAllocationRequest, PreparedSessionGeneration,
    RepositorySessionFactory, SessionGenerationActivation, SessionGenerationFactory,
    SessionGenerationOverlay, SessionGenerationRequest, SessionPersistenceSnapshot,
    default_allocate_new_session,
};
pub use observation::{SessionObservation, SessionResetReason, SessionUpdate, SessionVersion};
pub use options::{
    CreateSessionOptions, IntoSessionLocator, OpenSessionOptions, SessionBackendFactory,
    SessionBackendSpec, SessionPersistenceConfig, SessionSource,
};
pub use runtime_scope::LiveRuntimeScopeId;
mod isolated;
pub use isolated::{IsolatedSessionObservation, IsolatedSessionUsageSnapshot};
pub use replacement::AgentSessionReplacement;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};

use crate::SessionHeader;

use crate::{AgentSessionInitialState, ForkPosition, SessionError, SessionStore};
use isolated::IsolatedSessionRegistry;
use pi_core::{AbortHandle, AbortSignal};
use replacement::{ReplacementCancellation, ResolvedSessionTransition, SessionSlot, SessionTarget};

/// Owns and coordinates multiple active Pi sessions.
///
/// The active-session table is intentionally private. Frontends keep the
/// returned [`PiSession`] handles and do not coordinate a separate registry.
#[derive(Clone)]
pub struct MultiSessionManager {
    inner: Arc<MultiSessionManagerInner>,
}

struct MultiSessionManagerInner {
    factory: Arc<dyn SessionGenerationFactory>,
    sessions: Mutex<HashMap<String, PiSession>>,
    isolated_sessions: IsolatedSessionRegistry,
    operation_gate: Arc<tokio::sync::RwLock<()>>,
    closed: AtomicBool,
    shutdown: AbortHandle,
    shutdown_signal: AbortSignal,
}

/// A cloneable handle to one frontend-owned Pi session.
///
/// New, resume, fork, and reload replace the handle's current
/// [`AgentSession`] atomically while preserving the handle itself.
#[derive(Clone)]
pub struct PiSession {
    registration_id: Arc<str>,
    slot: SessionSlot,
    manager: Weak<MultiSessionManagerInner>,
}

/// A non-owning handle to a managed [`PiSession`].
///
/// Upgrading succeeds while the owning [`MultiSessionManager`] still has the
/// session registered.
#[derive(Clone)]
pub struct WeakPiSession {
    registration_id: Arc<str>,
    manager: Weak<MultiSessionManagerInner>,
}

#[derive(Debug, thiserror::Error)]
pub enum MultiSessionManagerError {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("multi-session manager is closed")]
    Closed,
    #[error("session is not managed by this multi-session manager")]
    UnknownSession,
    #[error("session is already active: {0}")]
    SessionAlreadyActive(String),
    #[error("invalid isolated session request: {0}")]
    InvalidIsolatedRequest(String),
}

enum SessionReplacementRequest {
    New {
        options: pi_plugin::NewSessionOptions,
    },
    Replace {
        options: Box<CreateSessionOptions>,
    },
    Resume {
        locator: String,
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

impl SessionReplacementRequest {
    async fn resolve(
        self,
        owner: &PiSession,
        manager: &MultiSessionManagerInner,
    ) -> Result<ResolvedSessionTransition, MultiSessionManagerError> {
        match self {
            Self::New { options } => {
                let current = owner.current();
                let header = current.store().header();
                let allocated = manager
                    .factory
                    .allocate_new_session(NewSessionAllocationRequest {
                        current_store: current.store(),
                        current_header: &header,
                        current_env: current.runtime().env(),
                        current_persistence: owner.slot.persistence_snapshot(),
                        requested_metadata: options.metadata.as_ref(),
                    })
                    .await?;
                if let Some(key) = allocated.storage_key() {
                    manager.ensure_storage_key_available(owner, key)?;
                }
                let parent_session_id = options
                    .parent_session
                    .as_deref()
                    .map(|locator| manager.resolve_parent_session_id(locator))
                    .transpose()?;
                Ok(ResolvedSessionTransition::New {
                    target: SessionTarget::Create {
                        persistence: allocated.persistence,
                        metadata: allocated.metadata,
                        wire_fields: allocated.wire_fields,
                        parent_session_id,
                        session_id: allocated.session_id,
                    },
                })
            }
            Self::Replace { options } => {
                let target = manager.create_target_from_options(Some(owner), *options)?;
                Ok(ResolvedSessionTransition::New { target })
            }
            Self::Resume {
                locator,
                store,
                publication,
            } => {
                let storage_key = store
                    .as_ref()
                    .and_then(|store| store.storage_key().map(str::to_owned))
                    .unwrap_or_else(|| manager.factory.normalize_storage_key(&locator));
                manager.ensure_storage_key_available(owner, &storage_key)?;
                Ok(ResolvedSessionTransition::Resume {
                    locator,
                    storage_key,
                    store,
                    publication,
                })
            }
            Self::Fork { entry_id, position } => {
                Ok(ResolvedSessionTransition::Fork { entry_id, position })
            }
            Self::Reload => Ok(ResolvedSessionTransition::Reload),
            Self::Refresh => Ok(ResolvedSessionTransition::Refresh),
        }
    }
}

/// Owns every manager-level capability for one session replacement until the
/// nested runtime transaction either commits or returns an error.
struct ManagedSessionReplacement {
    owner: PiSession,
    manager: Arc<MultiSessionManagerInner>,
    _operation: tokio::sync::OwnedRwLockWriteGuard<()>,
    cancellation: ReplacementCancellation,
}

/// Polls a lifecycle transaction in place and detaches only its unfinished
/// remainder when the requesting future is dropped.
struct CompleteOnDrop<T: Send + 'static> {
    future: Option<Pin<Box<dyn Future<Output = T> + Send>>>,
    runtime: tokio::runtime::Handle,
    polling: bool,
}

#[derive(Clone, Copy)]
enum UnclaimedSessionPolicy {
    Retain,
    Close,
}

struct SessionAcquisition {
    target: SessionTarget,
    existing: ExistingSessionPolicy,
    generation_overlay: SessionGenerationOverlay,
    initial_state: Option<AgentSessionInitialState>,
    initial_context: Option<crate::history::IsolatedContextSeed>,
    unclaimed: UnclaimedSessionPolicy,
}

struct AcquiredSession<G: Send + 'static> {
    session: Option<PiSession>,
    operation: Option<G>,
    manager: Arc<MultiSessionManagerInner>,
    policy: UnclaimedSessionPolicy,
    runtime: tokio::runtime::Handle,
}

impl<G: Send + 'static> AcquiredSession<G> {
    fn claim(mut self) -> (PiSession, G) {
        (
            self.session
                .take()
                .expect("acquired session must be available until claimed"),
            self.operation
                .take()
                .expect("acquisition guard must be available until claimed"),
        )
    }
}

impl<G: Send + 'static> Drop for AcquiredSession<G> {
    fn drop(&mut self) {
        if !matches!(self.policy, UnclaimedSessionPolicy::Close) {
            return;
        }
        let Some(session) = self.session.take() else {
            return;
        };
        // Release the shared acquisition guard before waiting for exclusive
        // cleanup. The registered path remains owned by the manager meanwhile.
        drop(self.operation.take());
        let manager = Arc::clone(&self.manager);
        drop(self.runtime.spawn(async move {
            let _operation = Arc::clone(&manager.operation_gate).write_owned().await;
            if manager.ensure_managed(&session).is_ok() {
                let _ = manager.close_session_tree_locked(&session).await;
            }
        }));
    }
}

impl<T: Send + 'static> Unpin for CompleteOnDrop<T> {}

impl<T: Send + 'static> Future for CompleteOnDrop<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        this.polling = true;
        let result = this
            .future
            .as_mut()
            .expect("completed lifecycle future must not be polled again")
            .as_mut()
            .poll(context);
        this.polling = false;
        if result.is_ready() {
            this.future.take();
        }
        result
    }
}

impl<T: Send + 'static> Drop for CompleteOnDrop<T> {
    fn drop(&mut self) {
        // A panic while polling must unwind normally; repolling a panicked
        // future is invalid. Ordinary cancellation happens between polls.
        if self.polling {
            return;
        }
        if let Some(future) = self.future.take() {
            drop(self.runtime.spawn(future));
        }
    }
}

fn complete_on_drop<T>(future: impl Future<Output = T> + Send + 'static) -> CompleteOnDrop<T>
where
    T: Send + 'static,
{
    CompleteOnDrop {
        future: Some(Box::pin(future)),
        runtime: tokio::runtime::Handle::current(),
        polling: false,
    }
}

impl MultiSessionManager {
    pub fn new<F>(factory: F) -> Self
    where
        F: SessionGenerationFactory + 'static,
    {
        let (shutdown, shutdown_signal) = AbortHandle::new();
        Self {
            inner: Arc::new(MultiSessionManagerInner {
                factory: Arc::new(factory),
                sessions: Mutex::new(HashMap::new()),
                isolated_sessions: IsolatedSessionRegistry::default(),
                operation_gate: Arc::new(tokio::sync::RwLock::new(())),
                closed: AtomicBool::new(false),
                shutdown,
                shutdown_signal,
            }),
        }
    }

    /// Creates and activates a new session, rejecting already-active file paths.
    pub async fn create_session(
        &self,
        options: CreateSessionOptions,
    ) -> Result<PiSession, MultiSessionManagerError> {
        let overlay = options.generation_overlay.clone();
        let target = self.inner.create_target_from_options(None, options)?;
        self.acquire(target, ExistingSessionPolicy::Reject, overlay)
            .await
    }

    /// Opens a storage locator or preloaded store, reusing its handle if it is already active.
    /// Options apply only when constructing a new handle.
    pub async fn open_session(
        &self,
        source: impl Into<SessionSource>,
        options: OpenSessionOptions,
    ) -> Result<PiSession, MultiSessionManagerError> {
        let target = match source.into() {
            SessionSource::Locator(locator) => {
                let storage_key = self.inner.factory.normalize_storage_key(&locator);
                SessionTarget::open(locator, storage_key)
            }
            SessionSource::Store(store) => SessionTarget::Reuse { store },
        };
        self.acquire(
            target,
            ExistingSessionPolicy::Reuse,
            options.generation_overlay,
        )
        .await
    }

    /// Returns the currently managed handles. Ordering is unspecified.
    pub fn sessions(&self) -> Vec<PiSession> {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    pub async fn close_session(&self, session: &PiSession) -> Result<(), MultiSessionManagerError> {
        self.inner.ensure_open()?;
        self.inner.ensure_managed(session)?;
        // A descendant may be inside replacement while holding the manager-wide lifecycle gate.
        // Mark and cancel the whole currently-owned tree before waiting for that gate, otherwise
        // owner close and the descendant replacement can wait on each other indefinitely.
        self.inner.request_close_session_tree(session);
        let manager = Arc::clone(&self.inner);
        let session = session.clone();
        complete_on_drop(async move {
            let _operation = manager.operation_gate.write().await;
            manager.ensure_open()?;
            manager.close_session_tree_locked(&session).await
        })
        .await
    }

    pub async fn shutdown(&self) -> Result<(), MultiSessionManagerError> {
        // Signal before waiting for the lifecycle gate. A replacement may be inside a new
        // generation's session_start callback while holding that gate; cancellation drops the
        // unpublished candidate and lets shutdown acquire the gate instead of deadlocking.
        self.inner.closed.store(true, Ordering::Release);
        self.inner.shutdown.abort();
        let _operation = self.inner.operation_gate.write().await;
        // Drain on repeated calls too: a previously cancelled shutdown future
        // must leave the registry's task ownership available for the next caller.
        self.inner.isolated_sessions.drain_all().await;
        let sessions = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
            .map(|(_, session)| session)
            .collect::<Vec<_>>();
        let mut first_error = None;
        for session in sessions {
            if let Err(error) = session.slot.shutdown().await
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(()), |error| Err(error.into()))
    }

    async fn acquire(
        &self,
        target: SessionTarget,
        existing: ExistingSessionPolicy,
        generation_overlay: SessionGenerationOverlay,
    ) -> Result<PiSession, MultiSessionManagerError> {
        let manager = Arc::clone(&self.inner);
        let operation = Arc::clone(&manager.operation_gate).write_owned().await;
        manager.ensure_open()?;
        let acquired = manager
            .acquire_with_guard(
                operation,
                SessionAcquisition {
                    target,
                    existing,
                    generation_overlay,
                    initial_state: None,
                    initial_context: None,
                    unclaimed: UnclaimedSessionPolicy::Retain,
                },
            )
            .await?;
        let (session, _operation) = acquired.claim();
        Ok(session)
    }
}

impl MultiSessionManagerInner {
    /// Once the lifecycle guard has been acquired, construction, activation,
    /// and registration finish together even if the requesting future is
    /// dropped. The returned guard lets isolated-session callers retain their
    /// shared exclusion through isolated-registry registration.
    async fn acquire_with_guard<G>(
        self: Arc<Self>,
        operation: G,
        acquisition: SessionAcquisition,
    ) -> Result<AcquiredSession<G>, MultiSessionManagerError>
    where
        G: Send + 'static,
    {
        complete_on_drop(async move {
            let SessionAcquisition {
                target,
                existing,
                generation_overlay,
                initial_state,
                initial_context,
                unclaimed,
            } = acquisition;
            let manager = Arc::clone(&self);
            let session = self
                .acquire_locked(
                    target,
                    existing,
                    generation_overlay,
                    initial_state,
                    initial_context,
                )
                .await?;
            Ok(AcquiredSession {
                session: Some(session),
                operation: Some(operation),
                manager,
                policy: unclaimed,
                runtime: tokio::runtime::Handle::current(),
            })
        })
        .await
    }

    async fn acquire_locked(
        self: &Arc<Self>,
        target: SessionTarget,
        existing: ExistingSessionPolicy,
        generation_overlay: SessionGenerationOverlay,
        initial_state: Option<AgentSessionInitialState>,
        initial_context: Option<crate::history::IsolatedContextSeed>,
    ) -> Result<PiSession, MultiSessionManagerError> {
        if let Some(target_key) = target.storage_key()
            && let Some(active) = self.session_by_storage_key(target_key)
        {
            return match existing {
                ExistingSessionPolicy::Reuse => Ok(active),
                ExistingSessionPolicy::Reject => Err(
                    MultiSessionManagerError::SessionAlreadyActive(target_key.to_string()),
                ),
            };
        }
        let runtime = SessionSlot::create_with_overlay_and_initial_state(
            Arc::clone(&self.factory),
            target,
            generation_overlay,
            initial_state,
            initial_context,
        )
        .await?;
        let registration_id: Arc<str> = Arc::from(uuid::Uuid::now_v7().to_string());
        let session = PiSession {
            registration_id: Arc::clone(&registration_id),
            slot: runtime,
            manager: Arc::downgrade(self),
        };
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(registration_id.to_string(), session.clone());
        session.current().bind_generation_owner(session.downgrade());
        self.factory.session_registered(&session);
        Ok(session)
    }

    fn request_close_session_tree(&self, root: &PiSession) {
        let mut pending = vec![root.clone()];
        let mut seen = HashSet::new();
        while let Some(session) = pending.pop() {
            if !seen.insert(session.registration_id().to_owned()) {
                continue;
            }
            session.slot.request_close();
            pending.extend(
                self.isolated_sessions
                    .owned_sessions(session.registration_id()),
            );
        }
    }

    async fn close_session_tree_locked(
        &self,
        root: &PiSession,
    ) -> Result<(), MultiSessionManagerError> {
        if !self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(root.registration_id())
        {
            return Err(MultiSessionManagerError::UnknownSession);
        }
        let mut pending = vec![root.clone()];
        let mut sessions = Vec::new();
        while let Some(session) = pending.pop() {
            let children = self
                .isolated_sessions
                .owned_sessions(session.registration_id());
            pending.extend(children);
            sessions.push(session);
        }
        self.isolated_sessions.drain_sessions(&sessions).await;
        for session in &sessions {
            self.isolated_sessions
                .remove_session(session.registration_id());
            self.sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(session.registration_id());
        }
        let mut first_error = None;
        for session in sessions.into_iter().rev() {
            if let Err(error) = session.slot.shutdown().await
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(()), |error| Err(error.into()))
    }
}

impl ManagedSessionReplacement {
    async fn begin(owner: PiSession) -> Result<Self, MultiSessionManagerError> {
        let manager = owner.manager()?;
        let operation = Arc::clone(&manager.operation_gate).write_owned().await;
        manager.ensure_open()?;
        manager.ensure_managed(&owner)?;
        let cancellation = owner.slot.begin_managed_replacement()?;
        Ok(Self {
            owner,
            manager,
            _operation: operation,
            cancellation,
        })
    }

    /// Dropping the caller's future detaches the unfinished transaction with
    /// its owned path guard through the last lifecycle await and publication.
    async fn run(
        self,
        request: SessionReplacementRequest,
    ) -> Result<AgentSessionReplacement, MultiSessionManagerError> {
        complete_on_drop(self.execute(request)).await
    }

    async fn execute(
        self,
        request: SessionReplacementRequest,
    ) -> Result<AgentSessionReplacement, MultiSessionManagerError> {
        let transition = request.resolve(&self.owner, &self.manager).await?;
        let replacement = tokio::select! {
            result = self.owner.slot.transition(transition) => result?,
            () = self.manager.shutdown_signal.wait() => {
                return Err(MultiSessionManagerError::Closed);
            }
            () = self.cancellation.signal().wait() => {
                return Err(SessionError::Closed.into());
            }
        };
        if replacement == AgentSessionReplacement::Replaced {
            self.owner
                .current()
                .bind_generation_owner(self.owner.downgrade());
            self.manager.factory.session_registered(&self.owner);
        }
        Ok(replacement)
    }
}

impl MultiSessionManagerInner {
    fn ensure_open(&self) -> Result<(), MultiSessionManagerError> {
        if self.closed.load(Ordering::Acquire) {
            Err(MultiSessionManagerError::Closed)
        } else {
            Ok(())
        }
    }

    fn session_by_storage_key(&self, key: &str) -> Option<PiSession> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .find(|session| session.storage_key().as_deref() == Some(key))
            .cloned()
    }

    fn create_target_from_options(
        &self,
        owner: Option<&PiSession>,
        options: CreateSessionOptions,
    ) -> Result<SessionTarget, MultiSessionManagerError> {
        let mut metadata =
            SessionHeader::metadata_from_map(options.metadata).map_err(SessionError::from)?;
        if let Some(parent_reference) = options.parent_reference.as_ref() {
            SessionHeader::update_metadata_value(
                &mut metadata,
                "pi.coding-agent.parentSession",
                Some(parent_reference),
            )
            .map_err(SessionError::from)?;
        }
        let parent_session_id = match (options.parent_session_id, options.parent_locator) {
            (Some(id), _) => Some(id),
            (None, Some(locator)) => Some(self.resolve_parent_session_id(&locator)?),
            (None, None) => None,
        };
        let target = SessionTarget::Create {
            persistence: options.persistence,
            metadata,
            wire_fields: options.wire_fields,
            parent_session_id,
            session_id: options.session_id,
        };
        if let Some(owner) = owner
            && let Some(key) = target.storage_key()
        {
            self.ensure_storage_key_available(owner, key)?;
        }
        Ok(target)
    }

    fn resolve_parent_session_id(&self, locator: &str) -> Result<String, MultiSessionManagerError> {
        let normalized = self.factory.normalize_storage_key(locator);
        if let Some(session) = self.session_by_storage_key(&normalized) {
            return Ok(session.id());
        }
        Ok(self.factory.resolve_parent_session_id(locator)?)
    }

    fn ensure_managed(&self, session: &PiSession) -> Result<(), MultiSessionManagerError> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(session.registration_id())
            .then_some(())
            .ok_or(MultiSessionManagerError::UnknownSession)
    }

    fn ensure_storage_key_available(
        &self,
        owner: &PiSession,
        key: &str,
    ) -> Result<(), MultiSessionManagerError> {
        let occupied = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .any(|session| {
                session.registration_id != owner.registration_id
                    && session.storage_key().as_deref() == Some(key)
            });
        if occupied {
            Err(MultiSessionManagerError::SessionAlreadyActive(
                key.to_string(),
            ))
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Copy)]
enum ExistingSessionPolicy {
    Reuse,
    Reject,
}

#[cfg(test)]
mod tests;
