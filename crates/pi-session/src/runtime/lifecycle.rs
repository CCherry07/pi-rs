//! Generation binding and activation of new or recovered sessions.
use super::activity::{ActivityGuard, ActivityPhase};
use super::{SESSION_CLOSED, SESSION_SHUTTING_DOWN, SESSION_TRANSITIONING};
use crate::{SessionShutdownEvent, SessionShutdownReason};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::atomic::{AtomicBool, AtomicU8};
use std::sync::{Arc, RwLock};

use pi_plugin::SessionDispatchContext;
use pi_runtime::PiRuntime;

use super::activity::{RecoveredQueue, SessionActivity};
use super::configuration::clamp_thinking_for_model;
use super::context::{ContextUpdates, restore_runtime_context_with_request};
use super::recovery::{SessionRecoveryPlan, recover_interrupted_state};
use super::selection_intent::ToolSelection;
use super::{AgentSession, SESSION_OPEN, bridge};
use crate::management::SessionPersistenceConfig;
use crate::runtime::events::AgentSessionEventHub;
use crate::{
    ActiveToolsEntry, AgentSessionOptions, GenericCompactionPolicy, ModelChangeEntry,
    SessionBackendSpec, SessionEntry, SessionError, SessionHeader, SessionIdentity,
    SessionJournalBackend, SessionModel, SessionStartEvent, SessionStartReason, SessionStore,
    ThinkingLevelEntry, next_unique_id,
};

/// A fully constructed session whose `session_start` lifecycle event has not
/// been emitted yet.
///
/// Multi-session hosts use this two-phase form to prepare a replacement while
/// the current session is still valid, then order the lifecycle transition as
/// old `session_shutdown` followed by new `session_start`.
pub(crate) struct PreparedAgentSession {
    session: Arc<AgentSession>,
    activation_commit: Option<Box<dyn FnOnce() + Send>>,
}

impl PreparedAgentSession {
    /// Returns a clone of the prepared generation before lifecycle activation.
    ///
    /// Hosts use this to bind generation-scoped capabilities that must already
    /// be available to the subsequent `session_start` callbacks.
    pub(crate) fn session(&self) -> Arc<AgentSession> {
        Arc::clone(&self.session)
    }

    /// Attaches generation-external state that must become visible with this
    /// prepared session, immediately before its `session_start` hooks run.
    ///
    /// Dropping the preparation without activating it drops the callback and
    /// its captures instead. Product adapters use RAII captures to roll back
    /// staged package and provider state on failed or cancelled preparation.
    pub(crate) fn with_activation_commit(
        mut self,
        commit: impl FnOnce() + Send + 'static,
    ) -> PreparedAgentSession {
        self.activation_commit = Some(match self.activation_commit.take() {
            Some(previous) => Box::new(move || {
                previous();
                commit();
            }),
            None => Box::new(commit),
        });
        self
    }

    pub(crate) async fn activate(mut self, event: SessionStartEvent) -> Arc<AgentSession> {
        if let Some(commit) = self.activation_commit.take() {
            commit();
        }
        self.session
            .plugin_driver()
            .session_start(self.session.session_dispatch_context(), &event)
            .await;
        self.session
    }
}

impl AgentSession {
    /// Creates and activates a pure ephemeral session with no filesystem path or disk I/O.
    pub async fn create_ephemeral(
        runtime: PiRuntime,
        options: AgentSessionOptions,
    ) -> Result<Arc<Self>, SessionError> {
        let session = Self::prepare_create_with_persistence(
            runtime,
            SessionPersistenceConfig::Ephemeral,
            options,
        )?
        .activate(SessionStartEvent {
            reason: SessionStartReason::Startup,
            previous_session_file: None,
        })
        .await;
        Ok(session)
    }

    /// Creates and activates a session backed by a caller-supplied [`SessionJournalBackend`].
    pub async fn create_with_backend(
        runtime: PiRuntime,
        backend: Box<dyn SessionJournalBackend>,
        options: AgentSessionOptions,
    ) -> Result<Arc<Self>, SessionError> {
        let storage_key = backend.storage_key();
        let session_file = backend.session_file().map(std::path::Path::to_path_buf);
        let backend_slot = std::sync::Mutex::new(Some(backend));
        let mut spec = SessionBackendSpec::from_factory(Arc::new(move || {
            backend_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .ok_or_else(|| {
                    crate::HistoryError::Storage(
                        "single-shot session backend already consumed".into(),
                    )
                })
        }));
        if let Some(key) = storage_key {
            spec = spec.with_storage_key(key);
        }
        if let Some(file) = session_file {
            spec = spec.with_session_file(file);
        }
        Self::create_with_spec(runtime, spec, options).await
    }

    /// Creates and activates a session backed by a [`SessionBackendSpec`].
    ///
    /// Preparation and activation are private to the session implementation:
    /// ```compile_fail
    /// fn prepare(runtime: pi_runtime::PiRuntime) {
    ///     pi_session::AgentSession::prepare_create_with_persistence(
    ///         runtime,
    ///         pi_session::SessionPersistenceConfig::Ephemeral,
    ///         Default::default(),
    ///     );
    /// }
    /// ```
    pub async fn create_with_spec(
        runtime: PiRuntime,
        spec: SessionBackendSpec,
        options: AgentSessionOptions,
    ) -> Result<Arc<Self>, SessionError> {
        let session = Self::prepare_create_with_persistence(
            runtime,
            SessionPersistenceConfig::Backend(spec),
            options,
        )?
        .activate(SessionStartEvent {
            reason: SessionStartReason::Startup,
            previous_session_file: None,
        })
        .await;
        Ok(session)
    }

    pub(crate) fn prepare_create_with_persistence(
        runtime: PiRuntime,
        persistence: SessionPersistenceConfig,
        mut options: AgentSessionOptions,
    ) -> Result<PreparedAgentSession, SessionError> {
        default_configure_session_message_conversion(&runtime)?;
        let tool_selection = Arc::new(ToolSelection::new(&runtime, &options));
        let desired_tools = tool_selection.reconcile(runtime.active_tools());
        let effective_tools = tool_selection.effective(desired_tools.clone());
        if effective_tools != runtime.active_tools() {
            runtime.set_active_tools(effective_tools)?;
        }
        let state = runtime.agent().state();
        let effective_thinking = clamp_thinking_for_model(
            &runtime,
            &state.provider_id,
            &state.model_id,
            state.thinking_level,
        );
        if effective_thinking != state.thinking_level {
            runtime.set_thinking_level(effective_thinking)?;
        }
        let state = runtime.agent().state();
        let initial_model = crate::InitialModelRequest::default()
            .requested(state.provider_id.clone(), state.model_id.as_str());
        if let Some(session_id) = &options.session_id {
            crate::history::validate_session_id(session_id)?;
        }
        let mut header = SessionHeader::new(
            options
                .session_id
                .clone()
                .unwrap_or_else(|| next_unique_id("session")),
        );
        header.metadata = options.header_metadata.take();
        for (key, value) in std::mem::take(&mut options.header_wire_fields) {
            header.set_wire_field(key, Some(value))?;
        }
        header.set_initial_active_tools(desired_tools)?;
        header.parent_session_id = options.parent_session_id.clone();
        runtime.agent().set_session_id(Some(header.id.clone()));
        let store = match persistence {
            SessionPersistenceConfig::Ephemeral => SessionStore::ephemeral(header)?,
            SessionPersistenceConfig::Backend(spec) => {
                SessionStore::with_backend(header, spec.build()?)?
            }
        };

        let initial_entries = vec![
            SessionEntry::ModelChange(ModelChangeEntry {
                provider: state.provider_id,
                model_id: state.model_id,
            }),
            SessionEntry::ThinkingLevelChange(ThinkingLevelEntry {
                thinking_level: state.thinking_level.as_str().to_string(),
            }),
        ];
        store.append_batch(initial_entries)?;
        let context = store.context_with_options(&options.context)?;
        // A new session records the runtime's already-validated selection.
        // Preserve it even when the model is intentionally absent from the
        // catalog; catalog fallback applies only while restoring old state.
        let _ = restore_runtime_context_with_request(
            &runtime,
            &context,
            initial_model,
            &tool_selection,
        )?;
        let session = Self::assemble(
            runtime,
            store,
            options,
            RecoveredQueue::default(),
            tool_selection,
        )?;
        Ok(PreparedAgentSession {
            session,
            activation_commit: None,
        })
    }

    /// Restores only data state from an already-opened [`SessionStore`].
    /// Plugin code, registries and resources always come from the supplied runtime.
    pub async fn open_store(
        runtime: PiRuntime,
        store: SessionStore,
        options: AgentSessionOptions,
    ) -> Result<Arc<Self>, SessionError> {
        let recovery = SessionRecoveryPlan::prepare(&store)?;
        let session = Self::prepare_loaded(runtime, store, options, recovery)?
            .activate(SessionStartEvent {
                reason: SessionStartReason::Startup,
                previous_session_file: None,
            })
            .await;
        Ok(session)
    }

    /// Loads an existing session from `backend` via [`SessionJournalBackend::load`]
    /// and activates a live [`AgentSession`].
    pub async fn open_backend(
        runtime: PiRuntime,
        backend: Box<dyn SessionJournalBackend>,
        options: AgentSessionOptions,
    ) -> Result<Arc<Self>, SessionError> {
        let store = SessionStore::open_backend(backend)?;
        Self::open_store(runtime, store, options).await
    }

    /// Reuses the in-memory log with recovery already prepared by the Manager,
    /// keeping an unmaterialized session lazy across reload.
    pub(crate) fn prepare_reuse_with_recovery(
        runtime: PiRuntime,
        store: SessionStore,
        options: AgentSessionOptions,
        recovery: SessionRecoveryPlan,
    ) -> Result<PreparedAgentSession, SessionError> {
        Self::prepare_loaded(runtime, store, options, recovery)
    }

    pub(super) fn prepare_loaded(
        runtime: PiRuntime,
        store: SessionStore,
        mut options: AgentSessionOptions,
        recovery: SessionRecoveryPlan,
    ) -> Result<PreparedAgentSession, SessionError> {
        let header = store.header();
        default_configure_session_message_conversion(&runtime)?;
        let recovered_queue = recover_interrupted_state(&store, recovery)?;
        let tool_selection = Arc::new(ToolSelection::new(&runtime, &options));
        runtime.agent().set_session_id(Some(header.id.clone()));
        let mut context = store.context_with_options(&options.context)?;
        let stored_model = context.model.clone();
        let stored_thinking_level = context.thinking_level.clone();
        let stored_active_tools = context.active_tool_names.clone();
        context
            .active_tool_names
            .get_or_insert_with(|| runtime.active_tools())
            .extend(std::mem::take(&mut options.additional_active_tools));
        options.initial_model_fallback_message = restore_runtime_context_with_request(
            &runtime,
            &context,
            options.initial_model.clone().session(context.model.clone()),
            &tool_selection,
        )?;
        let session = Self::assemble(runtime, store, options, recovered_queue, tool_selection)?;
        // Commit resolved configuration together after all initialization checks.
        // Replay must retain explicit resume overrides and new generation tools.
        let state = session.runtime.agent().state();
        let mut configuration = Vec::new();
        let model = SessionModel {
            provider: state.provider_id.clone(),
            model_id: state.model_id.clone(),
        };
        if stored_model.as_ref() != Some(&model) {
            configuration.push(SessionEntry::ModelChange(ModelChangeEntry {
                provider: state.provider_id,
                model_id: state.model_id,
            }));
        }
        if stored_thinking_level != state.thinking_level.as_str() {
            configuration.push(SessionEntry::ThinkingLevelChange(ThinkingLevelEntry {
                thinking_level: state.thinking_level.as_str().to_string(),
            }));
        }
        let desired_tools = session
            .activity
            .tool_selection
            .reconcile(context.active_tool_names.unwrap_or(state.active_tools));
        if stored_active_tools.as_ref() != Some(&desired_tools) {
            configuration.push(SessionEntry::ActiveToolsChange(ActiveToolsEntry {
                active_tool_names: desired_tools,
            }));
        }
        session.store.append_batch(configuration)?;
        Ok(PreparedAgentSession {
            session,
            activation_commit: None,
        })
    }

    pub(super) fn assemble(
        runtime: PiRuntime,
        store: SessionStore,
        options: AgentSessionOptions,
        recovered_queue: RecoveredQueue,
        tool_selection: Arc<ToolSelection>,
    ) -> Result<Arc<Self>, SessionError> {
        let events = AgentSessionEventHub::new(
            runtime.agent().state(),
            store.name(),
            recovered_queue.snapshot(),
        );
        let diagnostic_events = Arc::downgrade(&events);
        let diagnostic_subscriptions =
            runtime.observe_plugin_diagnostics(Arc::new(move |diagnostic| {
                if let Some(events) = diagnostic_events.upgrade() {
                    events.publish_plugin_error(diagnostic.clone());
                }
            }));
        let activity = Arc::new(SessionActivity::new(
            store.clone(),
            Arc::clone(&events),
            recovered_queue,
            Arc::clone(&tool_selection),
        ));
        let plugin_driver = runtime.plugin_driver();
        let header = store.header();
        let session_dispatch_context = SessionDispatchContext {
            identity: session_identity(
                &header,
                store
                    .session_file()
                    .map(Path::to_path_buf)
                    .or_else(|| store.storage_key().map(PathBuf::from))
                    .unwrap_or_default(),
            ),
            generation: runtime.generation(),
        };
        let session = Arc::new(Self {
            scoped_models: crate::resolve_model_scope(
                &options.model_switch.scope_patterns,
                &runtime.available_models(),
            ),
            context_updates: ContextUpdates::new(
                runtime.clone(),
                store.clone(),
                options.context,
                Arc::clone(&events),
                tool_selection,
            ),
            runtime,
            store,
            runtime_inventory: options.runtime_inventory,
            model_switch: options.model_switch,
            settings_writer: options.settings_writer,
            generation_freshness: options.generation_freshness,
            managed_candidate: AtomicBool::new(false),
            generation_owner: std::sync::OnceLock::new(),
            generation_owner_ready: tokio::sync::watch::channel(false).0,
            submission_abort_epoch: std::sync::OnceLock::new(),
            plugin_driver,
            diagnostic_subscriptions,
            executor: tokio::runtime::Handle::current(),
            session_dispatch_context,
            compaction_settings: Arc::new(RwLock::new(options.compaction)),
            compaction_settings_resolver: options.compaction_settings_resolver,
            context_window: options.context_window,
            branch_summary_reserve_tokens: options.branch_summary_reserve_tokens.unwrap_or(16_384),
            lifecycle_state: Arc::new(AtomicU8::new(SESSION_OPEN)),
            usage_recording_open: Arc::new(AtomicBool::new(true)),
            events,
            activity,
            retry_settings: Arc::new(RwLock::new(options.retry)),
            shell_executor: options.shell_executor,
            compaction_policy: options
                .compaction_policy
                .unwrap_or_else(|| Arc::new(GenericCompactionPolicy)),
            initial_model_fallback_message: std::sync::Mutex::new(
                options.initial_model_fallback_message,
            ),
            cached_context_tokens: std::sync::Mutex::new(None),
        });
        Self::install_session_turn_control(&session)?;
        bridge::attach(&session);
        Ok(session)
    }
}

pub(super) fn session_identity(header: &SessionHeader, path: PathBuf) -> SessionIdentity {
    SessionIdentity {
        id: header.id.clone(),
        path,
        parent_session_id: header.parent_session_id.clone(),
    }
}

pub(super) fn default_configure_session_message_conversion(
    runtime: &PiRuntime,
) -> Result<(), SessionError> {
    if runtime.agent().convert_to_llm().is_default() {
        runtime
            .agent()
            .configure(pi_agent::AgentConfigurationPatch {
                convert_to_llm: Some(runtime_message_converter()),
                ..pi_agent::AgentConfigurationPatch::default()
            })
            .map_err(|error| SessionError::Runtime(error.to_string()))?;
    }
    Ok(())
}

pub(crate) struct AgentSessionTransitionGuard {
    lifecycle_state: Arc<AtomicU8>,
}

struct AgentSessionShutdownGuard<'a>(&'a AgentSession);

impl Drop for AgentSessionShutdownGuard<'_> {
    fn drop(&mut self) {
        self.0.usage_recording_open.store(false, Ordering::Release);
        self.0
            .lifecycle_state
            .store(SESSION_CLOSED, Ordering::Release);
        self.0.generation_owner_ready.send_replace(true);
        for subscription in &self.0.diagnostic_subscriptions {
            subscription.close();
        }
        self.0.events.close_observers();
        self.0.runtime.retire_plugin_context();
    }
}

impl Drop for AgentSessionTransitionGuard {
    fn drop(&mut self) {
        let _ = self.lifecycle_state.compare_exchange(
            SESSION_TRANSITIONING,
            SESSION_OPEN,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

impl AgentSession {
    pub async fn shutdown(&self) {
        self.shutdown_with(SessionShutdownEvent {
            reason: SessionShutdownReason::Quit,
            target_session_file: None,
        })
        .await;
    }

    pub(crate) async fn shutdown_with(&self, event: SessionShutdownEvent) {
        let _operation = self.activity.begin(ActivityPhase::Updating).await;
        if self.is_closed() {
            return;
        }
        self.lifecycle_state
            .store(SESSION_SHUTTING_DOWN, Ordering::Release);
        // Hooks may persist their final checkpoint while their context is still
        // valid. Retire it even if shutdown is cancelled while awaiting a hook.
        let _shutdown = AgentSessionShutdownGuard(self);
        self.plugin_driver()
            .session_shutdown(self.session_dispatch_context(), &event)
            .await;
        // Hooks have finished their authorized checkpoint writes. Retire their
        // capabilities, freeze further observer publications, and project the
        // accepted tail before the Drop guard closes leases. This is not an I/O
        // flush and holds no activity-state, journal or observer registry lock.
        // Cancellation still takes the nonblocking Drop cleanup path.
        self.runtime.retire_plugin_context();
        let _ = self.events.retire_observers().await;
    }

    pub fn is_closed(&self) -> bool {
        self.lifecycle_state.load(Ordering::Acquire) == SESSION_CLOSED
    }

    /// Automatic freshness replacement must never interrupt another admitted
    /// activity. Reserve lifecycle and admission together, without aborting runs.
    pub(crate) fn begin_idle_replacement(
        &self,
    ) -> Result<AgentSessionTransitionGuard, SessionError> {
        let _operation = self.activity.try_begin()?;
        self.lifecycle_state
            .compare_exchange(
                SESSION_OPEN,
                SESSION_TRANSITIONING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map_err(|state| {
                if state == SESSION_CLOSED {
                    SessionError::Closed
                } else {
                    SessionError::Busy
                }
            })?;
        Ok(AgentSessionTransitionGuard {
            lifecycle_state: Arc::clone(&self.lifecycle_state),
        })
    }

    pub(crate) async fn begin_replacement(
        &self,
    ) -> Result<AgentSessionTransitionGuard, SessionError> {
        match self.lifecycle_state.compare_exchange(
            SESSION_OPEN,
            SESSION_TRANSITIONING,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {}
            Err(SESSION_CLOSED) => return Err(SessionError::Closed),
            Err(_) => return Err(SessionError::Busy),
        }

        let transition = AgentSessionTransitionGuard {
            lifecycle_state: Arc::clone(&self.lifecycle_state),
        };

        self.abort();
        self.abort_shell();
        self.wait_for_idle().await;
        let _operation = self.activity.begin(ActivityPhase::Updating).await;
        Ok(transition)
    }

    pub(super) fn ensure_open(&self) -> Result<(), SessionError> {
        match self.lifecycle_state.load(Ordering::Acquire) {
            SESSION_OPEN => Ok(()),
            SESSION_CLOSED => Err(SessionError::Closed),
            _ => Err(SessionError::Busy),
        }
    }

    pub(super) fn try_begin_operation(&self) -> Result<ActivityGuard<'_>, SessionError> {
        let operation = self.activity.try_begin()?;
        self.ensure_open()?;
        Ok(operation)
    }
}

/// Session runtime messages already contain projected summaries and bash output.
/// Keep typed custom messages in agent state until the provider request boundary,
/// and omit interrupted (`error`/`aborted`) assistant turns from provider replay.
pub(crate) fn runtime_message_converter() -> pi_agent::ConvertToLlm {
    pi_agent::ConvertToLlm::new(|messages| async move {
        messages
            .into_iter()
            .filter(|message| !crate::history::is_interrupted_assistant(message))
            .map(|message| message.into_provider_message())
            .collect()
    })
}
