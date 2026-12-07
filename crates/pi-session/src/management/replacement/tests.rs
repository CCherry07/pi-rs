use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use pi_agent::AgentOptions;
use pi_core::{Message, ModelId, PluginId, ProviderId, UserMessage};
use pi_plugin::{Plugin, RegisterContext};
use pi_runtime::PiRuntime;
use pi_test_support::ScriptedProviderPlugin;

use super::*;
use crate::{
    AgentSessionOptions, InMemorySessionRepository, MultiSessionManager, MultiSessionManagerError,
    PluginError, RepositorySessionFactory, SessionGenerationActivation, SessionPluginContext,
    SessionRepository,
};
use pi_plugin::PluginContextError;

#[derive(Clone)]
struct TestFactory {
    events: Arc<StdMutex<Vec<String>>>,
    requests: Arc<StdMutex<Vec<GenerationRequestSnapshot>>>,
    cancel_switch: Arc<AtomicBool>,
    fail_prepare: Arc<AtomicBool>,
    fail_session_plugin_load: Arc<AtomicBool>,
    prepare_count: Arc<AtomicUsize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GenerationRequestSnapshot {
    storage_key: Option<String>,
    session_file: Option<PathBuf>,
    reason: SessionStartReason,
    reload_model: Option<ModelSelection>,
    has_initial_state: bool,
}

impl TestFactory {
    fn new() -> Self {
        Self {
            events: Arc::new(StdMutex::new(Vec::new())),
            requests: Arc::new(StdMutex::new(Vec::new())),
            cancel_switch: Arc::new(AtomicBool::new(false)),
            fail_prepare: Arc::new(AtomicBool::new(false)),
            fail_session_plugin_load: Arc::new(AtomicBool::new(false)),
            prepare_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn record(&self, event: impl Into<String>) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event.into());
    }

    fn requests(&self) -> Vec<GenerationRequestSnapshot> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

struct LifecyclePlugin {
    events: Arc<StdMutex<Vec<String>>>,
    cancel_switch: Arc<AtomicBool>,
}

struct OverlayPlugin;

struct StagedActivation {
    committed: Arc<AtomicBool>,
    rolled_back: Arc<AtomicBool>,
    armed: bool,
}

impl StagedActivation {
    fn new(committed: Arc<AtomicBool>, rolled_back: Arc<AtomicBool>) -> Self {
        Self {
            committed,
            rolled_back,
            armed: true,
        }
    }

    fn commit(mut self) {
        self.committed.store(true, Ordering::Release);
        self.armed = false;
    }
}

impl Drop for StagedActivation {
    fn drop(&mut self) {
        if self.armed {
            self.rolled_back.store(true, Ordering::Release);
        }
    }
}

struct RecordedActivation {
    factory: TestFactory,
    label: &'static str,
    staged: Option<StagedActivation>,
}

impl SessionGenerationActivation for RecordedActivation {
    fn commit(mut self: Box<Self>) {
        if let Some(staged) = self.staged.take() {
            staged.commit();
        }
        self.factory.record(self.label);
    }
}

#[derive(Clone)]
struct ActivationFactory {
    inner: TestFactory,
    committed: Arc<AtomicBool>,
    rolled_back: Arc<AtomicBool>,
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[derive(Clone)]
struct BlockingReloadFactory {
    inner: TestFactory,
    started: Arc<tokio::sync::Notify>,
    dropped: Arc<AtomicBool>,
}

#[derive(Clone)]
struct BlockingResumeFactory {
    inner: TestFactory,
    started: Arc<tokio::sync::Notify>,
}

struct VirtualFileBackend {
    path: PathBuf,
}

impl crate::SessionJournalBackend for VirtualFileBackend {
    fn append_mutations(
        &mut self,
        _mutations: &[crate::SessionMutation],
    ) -> Result<(), crate::HistoryError> {
        Ok(())
    }

    fn session_file(&self) -> Option<&Path> {
        Some(&self.path)
    }
}

struct PreparedSwitchProbe {
    path: PathBuf,
    store: SessionStore,
    committed: Arc<AtomicBool>,
    rolled_back: Arc<AtomicBool>,
    publication_error: Option<&'static str>,
    armed: bool,
}

impl PreparedSwitchProbe {
    fn new(path: PathBuf, committed: Arc<AtomicBool>, rolled_back: Arc<AtomicBool>) -> Self {
        Self::with_publication_error(path, committed, rolled_back, None)
    }

    fn invalid(path: PathBuf, committed: Arc<AtomicBool>, rolled_back: Arc<AtomicBool>) -> Self {
        Self::with_publication_error(
            path,
            committed,
            rolled_back,
            Some("injected publication identity mismatch"),
        )
    }

    fn with_publication_error(
        path: PathBuf,
        committed: Arc<AtomicBool>,
        rolled_back: Arc<AtomicBool>,
        publication_error: Option<&'static str>,
    ) -> Self {
        let store = SessionStore::with_backend(
            SessionHeader::new("prepared"),
            Box::new(VirtualFileBackend { path: path.clone() }),
        )
        .unwrap();
        Self {
            path,
            store,
            committed,
            rolled_back,
            publication_error,
            armed: true,
        }
    }
}

impl pi_plugin::PreparedSessionSwitch for PreparedSwitchProbe {
    fn path(&self) -> &std::path::Path {
        &self.path
    }

    fn prepared_session_resource(&self) -> &(dyn std::any::Any + Send + Sync) {
        &self.store
    }

    fn validate_publication(&self) -> Result<(), PluginContextError> {
        match self.publication_error {
            Some(message) => Err(PluginContextError::Failed(message.to_string())),
            None => Ok(()),
        }
    }

    fn commit(mut self: Box<Self>) {
        self.committed.store(true, Ordering::Release);
        self.armed = false;
    }
}

impl Drop for PreparedSwitchProbe {
    fn drop(&mut self) {
        if self.armed {
            self.rolled_back.store(true, Ordering::Release);
        }
    }
}

#[async_trait]
impl SessionGenerationFactory for BlockingReloadFactory {
    async fn prepare_generation(
        &self,
        request: SessionGenerationRequest,
    ) -> Result<PreparedSessionGeneration, SessionError> {
        if request.reason == SessionStartReason::Reload {
            let _drop = DropFlag(Arc::clone(&self.dropped));
            self.started.notify_one();
            std::future::pending::<()>().await;
            unreachable!("cancelled reload preparation must never complete")
        }
        self.inner.prepare_generation(request).await
    }
}

#[async_trait]
impl SessionGenerationFactory for BlockingResumeFactory {
    async fn prepare_generation(
        &self,
        request: SessionGenerationRequest,
    ) -> Result<PreparedSessionGeneration, SessionError> {
        if request.reason == SessionStartReason::Resume {
            self.started.notify_one();
            std::future::pending::<()>().await;
            unreachable!("cancelled resume preparation must never complete")
        }
        self.inner.prepare_generation(request).await
    }
}

#[async_trait]
impl SessionGenerationFactory for ActivationFactory {
    async fn prepare_generation(
        &self,
        request: SessionGenerationRequest,
    ) -> Result<PreparedSessionGeneration, SessionError> {
        let generation = self.inner.prepare_generation(request).await?;
        Ok(generation
            .with_activation(RecordedActivation {
                factory: self.inner.clone(),
                label: "commit:first",
                staged: None,
            })
            .with_activation(RecordedActivation {
                factory: self.inner.clone(),
                label: "commit:second",
                staged: Some(StagedActivation::new(
                    Arc::clone(&self.committed),
                    Arc::clone(&self.rolled_back),
                )),
            }))
    }
}

#[pi_plugin::plugin]
impl Plugin for OverlayPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("session-overlay")
    }

    fn register(&self, _context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        Ok(())
    }
}

impl LifecyclePlugin {
    fn record(&self, event: impl Into<String>) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event.into());
    }
}

#[pi_plugin::plugin]
impl Plugin for LifecyclePlugin {
    fn id(&self) -> PluginId {
        PluginId::new("runtime-lifecycle")
    }

    async fn session_start(
        &self,
        _context: &SessionPluginContext,
        event: &SessionStartEvent,
    ) -> Result<(), PluginError> {
        self.record(format!("start:{:?}", event.reason));
        Ok(())
    }

    async fn session_before_switch(
        &self,
        _context: &SessionPluginContext,
        event: &SessionBeforeSwitchEvent,
    ) -> Result<Option<crate::SessionBeforeSwitchResult>, PluginError> {
        self.record(format!("before:{:?}", event.reason));
        Ok(Some(crate::SessionBeforeSwitchResult {
            cancel: self.cancel_switch.load(Ordering::Acquire),
        }))
    }

    async fn session_shutdown(
        &self,
        _context: &SessionPluginContext,
        event: &SessionShutdownEvent,
    ) -> Result<(), PluginError> {
        self.record(format!("shutdown:{:?}", event.reason));
        Ok(())
    }
}

#[async_trait]
impl SessionGenerationFactory for TestFactory {
    async fn prepare_generation(
        &self,
        request: SessionGenerationRequest,
    ) -> Result<PreparedSessionGeneration, SessionError> {
        self.prepare_count.fetch_add(1, Ordering::AcqRel);
        self.record(format!("prepare:{:?}", request.reason));
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(GenerationRequestSnapshot {
                storage_key: request.storage_key.clone(),
                session_file: request.session_file.clone(),
                reason: request.reason,
                reload_model: request.reload_model.clone(),
                has_initial_state: request.initial_state.is_some(),
            });
        if self.fail_prepare.load(Ordering::Acquire) {
            return Err(SessionError::Runtime(
                "fixture preparation failed".to_string(),
            ));
        }

        let generation_overlay = request.generation_overlay;
        let mut builder = PiRuntime::builder()
            .provider(ScriptedProviderPlugin::scripted([]))
            .agent_options(AgentOptions {
                provider_id: ProviderId::new("scripted"),
                model_id: ModelId::new("test"),
                ..AgentOptions::default()
            });
        builder = generation_overlay.apply_to(builder);
        let plugin_events = Arc::clone(&self.events);
        let cancel_switch = Arc::clone(&self.cancel_switch);
        let fail_session_plugin_load = Arc::clone(&self.fail_session_plugin_load);
        let runtime = builder
            .try_plugin_arc(move || {
                if fail_session_plugin_load.load(Ordering::Acquire) {
                    return Err("fixture session plugin load failed");
                }
                Ok(Arc::new(LifecyclePlugin {
                    events: Arc::clone(&plugin_events),
                    cancel_switch: Arc::clone(&cancel_switch),
                }) as Arc<dyn Plugin>)
            })
            .build()?;
        Ok(PreparedSessionGeneration::new(
            runtime,
            AgentSessionOptions::default(),
        ))
    }
}

#[tokio::test]
async fn factory_receives_resolved_generation_context_without_owning_session_storage() {
    let repo = InMemorySessionRepository::new();
    let key = InMemorySessionRepository::storage_key_for("session");
    let factory = TestFactory::new();
    let manager =
        MultiSessionManager::new(RepositorySessionFactory::new(repo.clone(), factory.clone()));
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("session").unwrap(),
        ))
        .await
        .unwrap();

    assert_eq!(session.storage_key().as_deref(), Some(key.as_str()));
    assert_eq!(
        factory.requests(),
        [GenerationRequestSnapshot {
            storage_key: Some(key.clone()),
            session_file: None,
            reason: SessionStartReason::Startup,
            reload_model: None,
            has_initial_state: false,
        }]
    );

    session.reload().await.unwrap();

    assert_eq!(session.storage_key().as_deref(), Some(key.as_str()));
    assert_eq!(
        factory.requests()[1],
        GenerationRequestSnapshot {
            storage_key: Some(key),
            session_file: None,
            reason: SessionStartReason::Reload,
            reload_model: Some(ModelSelection::new("scripted", "test")),
            has_initial_state: false,
        }
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn prepared_session_defers_external_state_until_activation() {
    let repo = InMemorySessionRepository::new();
    let inner = TestFactory::new();
    let committed = Arc::new(AtomicBool::new(false));
    let rolled_back = Arc::new(AtomicBool::new(false));
    let factory = ActivationFactory {
        inner: inner.clone(),
        committed: Arc::clone(&committed),
        rolled_back: Arc::clone(&rolled_back),
    };
    let start_event = SessionStartEvent {
        reason: SessionStartReason::Startup,
        previous_session_file: None,
    };
    let prepared = SessionSlot::prepare_session(
        &factory,
        SessionTarget::Create {
            persistence: SessionPersistenceConfig::Backend(
                repo.create_backend_spec("session").unwrap(),
            ),
            metadata: None,
            wire_fields: BTreeMap::new(),
            parent_session_id: None,
            session_id: None,
        },
        start_event.reason,
        SessionGenerationOverlay::default(),
        None,
        None,
        LiveRuntimeScopeId::new(),
        None,
    )
    .await
    .unwrap();

    assert!(!committed.load(Ordering::Acquire));
    assert!(!rolled_back.load(Ordering::Acquire));
    assert_eq!(inner.events(), ["prepare:Startup"]);

    let session = prepared.activate(start_event).await;

    assert!(committed.load(Ordering::Acquire));
    assert!(!rolled_back.load(Ordering::Acquire));
    assert_eq!(
        inner.events(),
        [
            "prepare:Startup",
            "commit:first",
            "commit:second",
            "start:Startup",
        ]
    );
    session.shutdown().await;
}

#[tokio::test]
async fn dropping_a_prepared_session_rolls_back_staged_external_state() {
    let repo = InMemorySessionRepository::new();
    let inner = TestFactory::new();
    let committed = Arc::new(AtomicBool::new(false));
    let rolled_back = Arc::new(AtomicBool::new(false));
    let factory = ActivationFactory {
        inner: inner.clone(),
        committed: Arc::clone(&committed),
        rolled_back: Arc::clone(&rolled_back),
    };
    let prepared = SessionSlot::prepare_session(
        &factory,
        SessionTarget::Create {
            persistence: SessionPersistenceConfig::Backend(
                repo.create_backend_spec("session").unwrap(),
            ),
            metadata: None,
            wire_fields: BTreeMap::new(),
            parent_session_id: None,
            session_id: None,
        },
        SessionStartReason::Startup,
        SessionGenerationOverlay::default(),
        None,
        None,
        LiveRuntimeScopeId::new(),
        None,
    )
    .await
    .unwrap();

    drop(prepared);

    assert!(!committed.load(Ordering::Acquire));
    assert!(rolled_back.load(Ordering::Acquire));
    assert_eq!(inner.events(), ["prepare:Startup"]);
}

#[tokio::test]
async fn transient_generation_overlay_is_rebuilt_across_reload_and_replacement() {
    let repo = InMemorySessionRepository::new();
    let loads = Arc::new(AtomicUsize::new(0));
    let factory_loads = Arc::clone(&loads);
    let overlay = SessionGenerationOverlay::new().with_plugin(move || {
        factory_loads.fetch_add(1, Ordering::AcqRel);
        Arc::new(OverlayPlugin)
    });
    let manager = MultiSessionManager::new(TestFactory::new());
    let session = manager
        .create_session(pi_session::CreateSessionOptions {
            generation_overlay: overlay,
            ..pi_session::CreateSessionOptions::backend_spec(
                repo.create_backend_spec("first").unwrap(),
            )
        })
        .await
        .unwrap();

    assert!(
        session
            .current()
            .runtime()
            .plugin_order()
            .contains(&PluginId::new("session-overlay"))
    );
    assert_eq!(loads.load(Ordering::Acquire), 1);

    session.reload().await.unwrap();
    assert!(
        session
            .current()
            .runtime()
            .plugin_order()
            .contains(&PluginId::new("session-overlay"))
    );
    assert_eq!(loads.load(Ordering::Acquire), 2);

    session
        .replace_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("second").unwrap(),
        ))
        .await
        .unwrap();
    assert!(
        session
            .current()
            .runtime()
            .plugin_order()
            .contains(&PluginId::new("session-overlay"))
    );
    assert_eq!(loads.load(Ordering::Acquire), 3);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn new_and_resume_publish_only_after_ordered_lifecycle_transition() {
    let repo = InMemorySessionRepository::new();
    let first_key = InMemorySessionRepository::storage_key_for("first");
    let second_key = InMemorySessionRepository::storage_key_for("second");
    let factory = TestFactory::new();
    let manager =
        MultiSessionManager::new(RepositorySessionFactory::new(repo.clone(), factory.clone()));
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("first").unwrap(),
        ))
        .await
        .unwrap();
    let mut changes = session.subscribe();
    let first = session.current();
    first.store().materialize().unwrap();

    let outcome = session
        .replace_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("second").unwrap(),
        ))
        .await
        .unwrap();

    assert_eq!(outcome, AgentSessionReplacement::Replaced);
    changes.changed().await.unwrap();
    let second = session.current();
    assert!(!Arc::ptr_eq(&first, &second));
    assert!(first.is_closed());
    assert!(matches!(
        first.set_name(Some("stale".to_string())).await,
        Err(SessionError::Closed)
    ));
    assert_eq!(second.store().storage_key(), Some(second_key.as_str()));
    assert_eq!(
        factory.events(),
        vec![
            "prepare:Startup",
            "start:Startup",
            "before:New",
            "prepare:New",
            "shutdown:New",
            "start:New",
        ]
    );

    let outcome = session.resume_session(&first_key).await.unwrap();

    assert_eq!(outcome, AgentSessionReplacement::Replaced);
    assert_eq!(session.storage_key().as_deref(), Some(first_key.as_str()));
    assert_eq!(
        &factory.events()[6..],
        [
            "before:Resume",
            "prepare:Resume",
            "shutdown:Resume",
            "start:Resume",
        ]
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn current_resume_uses_the_selected_source_directly() {
    let repo = InMemorySessionRepository::new();
    let source_store = repo
        .create_store(SessionHeader::new("native-resume"))
        .unwrap();
    let source_key = source_store.storage_key().unwrap().to_owned();
    source_store
        .append_message(Message::User(UserMessage::text("native", 1)))
        .unwrap();
    drop(source_store);
    let factory = TestFactory::new();
    let manager =
        MultiSessionManager::new(RepositorySessionFactory::new(repo.clone(), factory.clone()));
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("current").unwrap(),
        ))
        .await
        .unwrap();

    let outcome = session.resume_session(&source_key).await.unwrap();

    assert_eq!(outcome, AgentSessionReplacement::Replaced);
    assert_eq!(session.storage_key().as_deref(), Some(source_key.as_str()));
    assert_eq!(
        factory.requests()[1].storage_key.as_deref(),
        Some(source_key.as_str())
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn new_session_resolves_an_unsaved_parent_path_to_its_id() {
    let repo = InMemorySessionRepository::new();
    let parent_key = InMemorySessionRepository::storage_key_for("parent");
    let child_key = InMemorySessionRepository::storage_key_for("child");
    let manager = MultiSessionManager::new(RepositorySessionFactory::new(
        repo.clone(),
        TestFactory::new(),
    ));
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("parent").unwrap(),
        ))
        .await
        .unwrap();
    let parent_id = session.id();

    session
        .replace_session(
            pi_session::CreateSessionOptions::backend_spec(
                repo.create_backend_spec("child").unwrap(),
            )
            .parent_locator(&parent_key),
        )
        .await
        .unwrap();
    session.reload().await.unwrap();

    assert_eq!(
        session.current().store().header().parent_session_id,
        Some(parent_id.clone())
    );
    assert!(repo.read_document(&parent_key).is_err());
    assert!(repo.read_document(&child_key).is_err());
    session.current().store().materialize().unwrap();
    assert_eq!(
        repo.read_document(&child_key)
            .unwrap()
            .header
            .parent_session_id,
        Some(parent_id)
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn new_session_reads_a_saved_parent_id_without_rewriting_its_file() {
    let repo = InMemorySessionRepository::new();
    let parent_store = repo
        .create_store(SessionHeader::new("saved-parent-id"))
        .unwrap();
    let parent_key = parent_store.storage_key().unwrap().to_owned();
    let original = parent_store.encode_jsonl().unwrap();
    drop(parent_store);
    let manager = MultiSessionManager::new(RepositorySessionFactory::new(
        repo.clone(),
        TestFactory::new(),
    ));
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("initial").unwrap(),
        ))
        .await
        .unwrap();

    session
        .replace_session(
            pi_session::CreateSessionOptions::backend_spec(
                repo.create_backend_spec("child").unwrap(),
            )
            .parent_locator(&parent_key),
        )
        .await
        .unwrap();

    assert_eq!(
        session
            .current()
            .store()
            .header()
            .parent_session_id
            .as_deref(),
        Some("saved-parent-id")
    );
    assert_eq!(
        repo.open(&parent_key).unwrap().encode_jsonl().unwrap(),
        original
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn new_session_rejects_an_unknown_parent_without_replacing_the_current_session() {
    let repo = InMemorySessionRepository::new();
    let child_key = InMemorySessionRepository::storage_key_for("child");
    let factory = TestFactory::new();
    let manager =
        MultiSessionManager::new(RepositorySessionFactory::new(repo.clone(), factory.clone()));
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("initial").unwrap(),
        ))
        .await
        .unwrap();
    let current = session.current();

    assert!(
        session
            .replace_session(
                pi_session::CreateSessionOptions::backend_spec(
                    repo.create_backend_spec("child").unwrap(),
                )
                .parent_locator(InMemorySessionRepository::storage_key_for("missing")),
            )
            .await
            .is_err()
    );

    assert!(Arc::ptr_eq(&current, &session.current()));
    assert!(!current.is_closed());
    assert!(repo.read_document(&child_key).is_err());
    assert_eq!(factory.prepare_count.load(Ordering::Acquire), 1);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn fork_copies_the_selected_branch_and_replaces_with_fork_lifecycle() {
    let repo = InMemorySessionRepository::new();
    let first_key = InMemorySessionRepository::storage_key_for("first");
    let factory = TestFactory::new();
    let manager = MultiSessionManager::new(factory.clone());
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("first").unwrap(),
        ))
        .await
        .unwrap();
    let first = session.current();
    let user = first
        .store()
        .append_message(Message::User(UserMessage::text("fork here", 1)))
        .unwrap();
    first.store().materialize().unwrap();

    let outcome = session
        .fork_session(&user, ForkPosition::Before)
        .await
        .unwrap();

    assert_eq!(outcome, AgentSessionReplacement::Replaced);
    assert!(first.is_closed());
    let fork = session.current();
    assert!(fork.store().storage_key().is_some());
    assert_ne!(fork.store().storage_key(), Some(first_key.as_str()));
    assert_eq!(
        fork.store().header().parent_session_id.as_deref(),
        Some(first.store().header().id.as_str())
    );
    assert!(fork.store().get_entry(&user).is_none());
    assert_eq!(
        &factory.events()[2..],
        ["prepare:Fork", "shutdown:Fork", "start:Fork"]
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelled_switch_does_not_prepare_or_replace() {
    let repo = InMemorySessionRepository::new();
    let factory = TestFactory::new();
    let manager = MultiSessionManager::new(factory.clone());
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("first").unwrap(),
        ))
        .await
        .unwrap();
    let first = session.current();
    factory.cancel_switch.store(true, Ordering::Release);

    let outcome = session
        .replace_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("second").unwrap(),
        ))
        .await
        .unwrap();

    assert_eq!(outcome, AgentSessionReplacement::Cancelled);
    assert!(Arc::ptr_eq(&first, &session.current()));
    assert_eq!(factory.prepare_count.load(Ordering::Acquire), 1);
    assert_eq!(
        factory.events(),
        vec!["prepare:Startup", "start:Startup", "before:New"]
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn preparation_failure_keeps_current_session_active() {
    let repo = InMemorySessionRepository::new();
    let factory = TestFactory::new();
    let manager = MultiSessionManager::new(factory.clone());
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("first").unwrap(),
        ))
        .await
        .unwrap();
    let first = session.current();
    factory.fail_prepare.store(true, Ordering::Release);

    let error = session
        .replace_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("second").unwrap(),
        ))
        .await
        .unwrap_err();

    assert!(matches!(error, MultiSessionManagerError::Session(_)));
    assert!(Arc::ptr_eq(&first, &session.current()));
    assert!(!first.is_closed());
    first
        .set_name(Some("still active".to_string()))
        .await
        .unwrap();
    assert_eq!(
        factory.events(),
        vec![
            "prepare:Startup",
            "start:Startup",
            "before:New",
            "prepare:New",
        ]
    );
    factory.fail_prepare.store(false, Ordering::Release);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn prepared_resume_rolls_back_publication_on_preparation_failure() {
    let repo = InMemorySessionRepository::new();
    let prepared_path = PathBuf::from("virtual/prepared.jsonl");
    let factory = TestFactory::new();
    let manager = MultiSessionManager::new(factory.clone());
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("first").unwrap(),
        ))
        .await
        .unwrap();
    let current = session.current();
    let committed = Arc::new(AtomicBool::new(false));
    let rolled_back = Arc::new(AtomicBool::new(false));
    factory.fail_prepare.store(true, Ordering::Release);

    let error = session
        .resume_prepared_session(Box::new(PreparedSwitchProbe::new(
            prepared_path,
            Arc::clone(&committed),
            Arc::clone(&rolled_back),
        )))
        .await
        .unwrap_err();

    assert!(matches!(error, MultiSessionManagerError::Session(_)));
    assert!(!committed.load(Ordering::Acquire));
    assert!(rolled_back.load(Ordering::Acquire));
    assert!(Arc::ptr_eq(&current, &session.current()));
    assert!(!current.is_closed());
    factory.fail_prepare.store(false, Ordering::Release);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn prepared_resume_validation_failure_aborts_before_publication() {
    let repo = InMemorySessionRepository::new();
    let prepared_path = PathBuf::from("virtual/prepared.jsonl");
    let inner = TestFactory::new();
    let generation_committed = Arc::new(AtomicBool::new(false));
    let generation_rolled_back = Arc::new(AtomicBool::new(false));
    let manager = MultiSessionManager::new(ActivationFactory {
        inner: inner.clone(),
        committed: Arc::clone(&generation_committed),
        rolled_back: Arc::clone(&generation_rolled_back),
    });
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("first").unwrap(),
        ))
        .await
        .unwrap();
    let current = session.current();
    let baseline_events = inner.events().len();
    generation_committed.store(false, Ordering::Release);
    generation_rolled_back.store(false, Ordering::Release);
    let publication_committed = Arc::new(AtomicBool::new(false));
    let publication_rolled_back = Arc::new(AtomicBool::new(false));

    let error = session
        .resume_prepared_session(Box::new(PreparedSwitchProbe::invalid(
            prepared_path,
            Arc::clone(&publication_committed),
            Arc::clone(&publication_rolled_back),
        )))
        .await
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("injected publication identity mismatch")
    );
    assert!(!publication_committed.load(Ordering::Acquire));
    assert!(publication_rolled_back.load(Ordering::Acquire));
    assert!(!generation_committed.load(Ordering::Acquire));
    assert!(generation_rolled_back.load(Ordering::Acquire));
    assert!(Arc::ptr_eq(&current, &session.current()));
    assert!(!current.is_closed());
    current
        .set_name(Some("still active".to_string()))
        .await
        .unwrap();
    assert_eq!(
        &inner.events()[baseline_events..],
        ["before:Resume", "prepare:Resume"]
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn close_cancels_prepared_resume_and_rolls_back_publication() {
    let repo = InMemorySessionRepository::new();
    let prepared_path = PathBuf::from("virtual/prepared.jsonl");
    let started = Arc::new(tokio::sync::Notify::new());
    let manager = MultiSessionManager::new(BlockingResumeFactory {
        inner: TestFactory::new(),
        started: Arc::clone(&started),
    });
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("first").unwrap(),
        ))
        .await
        .unwrap();
    let committed = Arc::new(AtomicBool::new(false));
    let rolled_back = Arc::new(AtomicBool::new(false));
    let replacement = tokio::spawn({
        let session = session.clone();
        let committed = Arc::clone(&committed);
        let rolled_back = Arc::clone(&rolled_back);
        async move {
            session
                .resume_prepared_session(Box::new(PreparedSwitchProbe::new(
                    prepared_path,
                    committed,
                    rolled_back,
                )))
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), started.notified())
        .await
        .expect("resume preparation started");

    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        manager.close_session(&session),
    )
    .await
    .expect("close must cancel resume preparation")
    .unwrap();

    assert!(matches!(
        replacement.await.unwrap(),
        Err(MultiSessionManagerError::Session(SessionError::Closed))
    ));
    assert!(!committed.load(Ordering::Acquire));
    assert!(rolled_back.load(Ordering::Acquire));
    assert!(session.current().is_closed());
    assert!(manager.sessions().is_empty());
}

#[tokio::test]
async fn session_plugin_load_failure_keeps_whole_generation_active() {
    let repo = InMemorySessionRepository::new();
    let factory = TestFactory::new();
    let manager = MultiSessionManager::new(factory.clone());
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("session").unwrap(),
        ))
        .await
        .unwrap();
    let current = session.current();
    factory
        .fail_session_plugin_load
        .store(true, Ordering::Release);

    let error = session.reload().await.unwrap_err();

    assert!(
        error
            .to_string()
            .contains("fixture session plugin load failed")
    );
    assert!(Arc::ptr_eq(&current, &session.current()));
    assert!(!current.is_closed());
    assert_eq!(
        factory.events(),
        ["prepare:Startup", "start:Startup", "prepare:Reload"]
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn close_session_cancels_an_unpublished_reload_without_closing_the_manager() {
    let repo = InMemorySessionRepository::new();
    let started = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let factory = BlockingReloadFactory {
        inner: TestFactory::new(),
        started: Arc::clone(&started),
        dropped: Arc::clone(&dropped),
    };
    let manager = MultiSessionManager::new(factory);
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("first").unwrap(),
        ))
        .await
        .unwrap();
    let reload = tokio::spawn({
        let session = session.clone();
        async move { session.reload().await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), started.notified())
        .await
        .expect("reload preparation started");

    let (first_close, duplicate_close) =
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(
                manager.close_session(&session),
                manager.close_session(&session)
            )
        })
        .await
        .expect("duplicate closes must not wait forever behind reload");
    assert!(
        (first_close.is_ok()
            && matches!(
                duplicate_close,
                Err(MultiSessionManagerError::UnknownSession)
            ))
            || (duplicate_close.is_ok()
                && matches!(first_close, Err(MultiSessionManagerError::UnknownSession)))
    );
    assert!(dropped.load(Ordering::Acquire));
    assert!(matches!(
        reload.await.unwrap(),
        Err(MultiSessionManagerError::Session(SessionError::Closed))
    ));
    assert!(session.current().is_closed());
    assert!(manager.sessions().is_empty());

    let second = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("second").unwrap(),
        ))
        .await
        .expect("per-session close must leave the manager open");
    manager.close_session(&second).await.unwrap();
}

#[tokio::test]
async fn owner_close_cancels_unpublished_descendant_reload_before_lifecycle_gate() {
    let repo = InMemorySessionRepository::new();
    let started = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let factory = BlockingReloadFactory {
        inner: TestFactory::new(),
        started: Arc::clone(&started),
        dropped: Arc::clone(&dropped),
    };
    let manager = MultiSessionManager::new(factory);
    let owner = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("owner").unwrap(),
        ))
        .await
        .unwrap();
    let child = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("child").unwrap(),
        ))
        .await
        .unwrap();
    let grandchild = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("grandchild").unwrap(),
        ))
        .await
        .unwrap();
    manager
        .inner
        .isolated_sessions
        .restore(owner.registration_id().to_owned(), child.clone());
    manager
        .inner
        .isolated_sessions
        .restore(child.registration_id().to_owned(), grandchild.clone());
    let reload = tokio::spawn({
        let grandchild = grandchild.clone();
        async move { grandchild.reload().await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), started.notified())
        .await
        .expect("grandchild reload preparation started");

    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        manager.close_session(&owner),
    )
    .await
    .expect("owner close must not wait forever behind a descendant reload")
    .unwrap();
    assert!(dropped.load(Ordering::Acquire));
    assert!(matches!(
        reload.await.unwrap(),
        Err(MultiSessionManagerError::Session(SessionError::Closed))
    ));
    assert!(owner.current().is_closed());
    assert!(child.current().is_closed());
    assert!(grandchild.current().is_closed());
    assert!(manager.sessions().is_empty());

    let sibling = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("sibling").unwrap(),
        ))
        .await
        .expect("tree close must leave the manager open");
    manager.close_session(&sibling).await.unwrap();
}

#[tokio::test]
async fn manager_shutdown_cancels_an_unpublished_reload_before_waiting_for_the_lifecycle_gate() {
    let repo = InMemorySessionRepository::new();
    let started = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let factory = BlockingReloadFactory {
        inner: TestFactory::new(),
        started: Arc::clone(&started),
        dropped: Arc::clone(&dropped),
    };
    let manager = MultiSessionManager::new(factory);
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("session").unwrap(),
        ))
        .await
        .unwrap();
    let reload = tokio::spawn({
        let session = session.clone();
        async move { session.reload().await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), started.notified())
        .await
        .expect("reload preparation started");

    tokio::time::timeout(std::time::Duration::from_secs(1), manager.shutdown())
        .await
        .expect("shutdown must not wait forever behind reload")
        .unwrap();
    assert!(dropped.load(Ordering::Acquire));
    assert!(matches!(
        reload.await.unwrap(),
        Err(MultiSessionManagerError::Closed)
    ));
    assert!(session.current().is_closed());
}

#[tokio::test]
async fn reload_rebuilds_the_whole_session_and_manager_shutdown_is_idempotent() {
    let repo = InMemorySessionRepository::new();
    let key = InMemorySessionRepository::storage_key_for("session");
    let factory = TestFactory::new();
    let manager = MultiSessionManager::new(factory.clone());
    let session = manager
        .create_session(pi_session::CreateSessionOptions::backend_spec(
            repo.create_backend_spec("session").unwrap(),
        ))
        .await
        .unwrap();
    let first = session.current();
    assert!(repo.read_document(&key).is_err());

    session.reload().await.unwrap();

    assert!(!Arc::ptr_eq(&first, &session.current()));
    assert_eq!(session.storage_key().as_deref(), Some(key.as_str()));
    assert!(repo.read_document(&key).is_err());
    assert!(!session.current().store().is_materialized());
    assert_eq!(
        factory.events(),
        vec![
            "prepare:Startup",
            "start:Startup",
            "prepare:Reload",
            "shutdown:Reload",
            "start:Reload",
        ]
    );

    manager.shutdown().await.unwrap();
    manager.shutdown().await.unwrap();
    assert_eq!(
        factory.events().last().map(String::as_str),
        Some("shutdown:Quit")
    );
    assert!(matches!(
        session.reload().await.unwrap_err(),
        MultiSessionManagerError::Closed
    ));
}
