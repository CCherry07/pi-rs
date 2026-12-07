use crate::{InMemorySessionRepository, SessionRepository};
use async_trait::async_trait;
use pi_core::{CustomMessageInput, ModelSelection};
use pi_plugin::Plugin;
use pi_plugin::{IsolatedSessionOptions, IsolatedSessionRequest};
use std::sync::atomic::AtomicUsize;

use pi_agent::AgentOptions;
use pi_core::{
    ContentBlock, CustomMessageContent, Message, ModelId, ProviderId, ResponseMetadata, StopReason,
    StreamEvent, Usage,
};
use pi_runtime::PiRuntime;
use pi_test_support::{ScriptedProviderPlugin, ScriptedTurn};

use super::*;
use crate::{
    AgentSessionOptions, PluginError, SessionPluginContext, SessionShutdownEvent, SessionStartEvent,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplacementPause {
    Prepare,
    Shutdown,
    Start,
}

#[derive(Clone, Default)]
struct ReplacementGates {
    pause: Arc<Mutex<Option<ReplacementPause>>>,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    registered: Arc<tokio::sync::Notify>,
    activation_committed: Arc<AtomicBool>,
    shutdowns: Arc<AtomicUsize>,
}

impl ReplacementGates {
    fn pause_at(&self, phase: ReplacementPause) {
        *self
            .pause
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(phase);
    }

    async fn wait_at(&self, phase: ReplacementPause) {
        let paused = *self
            .pause
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if paused == Some(phase) {
            self.entered.notify_one();
            self.release.notified().await;
        }
    }

    fn resume(&self) {
        *self
            .pause
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.release.notify_one();
    }
}

struct GatedLifecyclePlugin(ReplacementGates);

struct GatedActivation(Arc<AtomicBool>);

impl SessionGenerationActivation for GatedActivation {
    fn commit(self: Box<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

#[pi_plugin::plugin]
impl Plugin for GatedLifecyclePlugin {
    fn id(&self) -> pi_core::PluginId {
        pi_core::PluginId::new("replacement-gate")
    }

    async fn session_start(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionStartEvent,
    ) -> Result<(), PluginError> {
        self.0.wait_at(ReplacementPause::Start).await;
        Ok(())
    }

    async fn session_shutdown(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionShutdownEvent,
    ) -> Result<(), PluginError> {
        self.0.shutdowns.fetch_add(1, Ordering::AcqRel);
        self.0.wait_at(ReplacementPause::Shutdown).await;
        Ok(())
    }
}

#[derive(Clone)]
struct GatedGenerationFactory(ReplacementGates);

#[async_trait]
impl SessionGenerationFactory for GatedGenerationFactory {
    fn session_registered(&self, _session: &PiSession) {
        self.0.registered.notify_one();
    }

    async fn prepare_generation(
        &self,
        request: SessionGenerationRequest,
    ) -> Result<PreparedSessionGeneration, SessionError> {
        self.0.wait_at(ReplacementPause::Prepare).await;
        let runtime = request
            .generation_overlay
            .apply_to(PiRuntime::builder())
            .plugin(GatedLifecyclePlugin(self.0.clone()))
            .provider(ScriptedProviderPlugin::scripted([]))
            .agent_options(AgentOptions {
                provider_id: ProviderId::new("scripted"),
                model_id: ModelId::new("test"),
                ..AgentOptions::default()
            })
            .build()?;
        let options = AgentSessionOptions::default();
        Ok(PreparedSessionGeneration::new(runtime, options)
            .with_activation(GatedActivation(Arc::clone(&self.0.activation_committed))))
    }
}

fn scripted_generation_factory(
    turns: Vec<ScriptedTurn>,
) -> impl SessionGenerationFactory + 'static {
    move |request: SessionGenerationRequest| {
        let turns = turns.clone();
        async move {
            let runtime = request
                .generation_overlay
                .apply_to(PiRuntime::builder())
                .provider(ScriptedProviderPlugin::scripted(turns))
                .agent_options(AgentOptions {
                    provider_id: ProviderId::new("scripted"),
                    model_id: ModelId::new("test"),
                    ..AgentOptions::default()
                })
                .build()?;
            Ok(PreparedSessionGeneration::new(
                runtime,
                AgentSessionOptions::default(),
            ))
        }
    }
}

fn test_manager(repo: &InMemorySessionRepository) -> MultiSessionManager {
    test_manager_with_repo(repo, [])
}

fn test_manager_with_repo(
    repo: &InMemorySessionRepository,
    turns: impl IntoIterator<Item = ScriptedTurn>,
) -> MultiSessionManager {
    MultiSessionManager::new(RepositorySessionFactory::new(
        repo.clone(),
        scripted_generation_factory(turns.into_iter().collect()),
    ))
}

fn text_turn_with_usage(text: &str, total_tokens: u64) -> ScriptedTurn {
    ScriptedTurn::Events(vec![
        StreamEvent::Start {
            metadata: ResponseMetadata::new("scripted".into(), "test".into(), "scripted", 0),
        },
        StreamEvent::TextStart { content_index: 0 },
        StreamEvent::TextDelta {
            content_index: 0,
            delta: text.to_string(),
        },
        StreamEvent::TextEnd {
            content_index: 0,
            text_signature: None,
        },
        StreamEvent::Done {
            reason: StopReason::Stop,
            usage: Usage {
                input: total_tokens,
                total_tokens,
                ..Usage::default()
            },
        },
    ])
}

fn test_manager_with_turns(turns: impl IntoIterator<Item = ScriptedTurn>) -> MultiSessionManager {
    MultiSessionManager::new(scripted_generation_factory(turns.into_iter().collect()))
}

#[tokio::test]
async fn in_memory_session_stays_in_memory_after_response_reload_fork_and_new_session() {
    let repo = InMemorySessionRepository::new();
    let manager = test_manager_with_repo(&repo, [ScriptedTurn::Text("answer".into())]);
    let session = manager
        .create_session(CreateSessionOptions::ephemeral())
        .await
        .unwrap();

    session.current().prompt("first request").await.unwrap();
    let document = session.current().history().load().unwrap();
    assert_eq!(document.messages().len(), 2);
    assert!(!session.current().history().is_persistent());
    assert!(!session.current().history().is_materialized());
    assert!(session.storage_key().is_none());
    assert!(repo.list().unwrap().is_empty());
    let first_user = document
        .entries
        .iter()
        .find(|record| {
            matches!(record.entry.as_ref(),
            crate::SessionEntry::Message(entry) if entry.message.role() == "user")
        })
        .unwrap()
        .id
        .clone();

    session.reload().await.unwrap();
    assert_eq!(
        session.current().history().load().unwrap().messages().len(),
        2
    );
    assert!(!session.current().history().is_persistent());
    session
        .fork_session(first_user, crate::ForkPosition::Before)
        .await
        .unwrap();
    assert!(!session.current().history().is_persistent());
    assert!(
        session
            .current()
            .history()
            .load()
            .unwrap()
            .messages()
            .is_empty()
    );
    session.current().prompt("after fork").await.unwrap();
    assert_eq!(
        session.current().history().load().unwrap().messages().len(),
        2
    );

    session
        .new_session(pi_plugin::NewSessionOptions::default())
        .await
        .unwrap();
    assert!(!session.current().history().is_persistent());
    assert!(
        session
            .current()
            .history()
            .load()
            .unwrap()
            .messages()
            .is_empty()
    );
    session.current().prompt("after new session").await.unwrap();
    assert_eq!(
        session.current().history().load().unwrap().messages().len(),
        2
    );
    manager.shutdown().await.unwrap();
    assert!(repo.list().unwrap().is_empty());
}

#[tokio::test]
async fn in_memory_session_does_not_read_or_write_its_existing_identity_path() {
    let repo = InMemorySessionRepository::new();
    let manager = test_manager_with_repo(&repo, [ScriptedTurn::Text("answer".into())]);
    let session = manager
        .create_session(CreateSessionOptions::ephemeral().session_id("requested-id".to_string()))
        .await
        .unwrap();

    assert_eq!(session.id(), "requested-id");
    assert!(session.storage_key().is_none());
    assert!(!session.current().history().is_persistent());
    assert!(!session.current().history().is_materialized());

    session.current().prompt("request").await.unwrap();
    assert!(repo.list().unwrap().is_empty());
    let document = session.current().history().load().unwrap();
    let first_user = document
        .entries
        .iter()
        .find(|record| {
            matches!(
                record.entry.as_ref(),
                crate::SessionEntry::Message(entry) if entry.message.role() == "user"
            )
        })
        .unwrap()
        .id
        .clone();

    session.reload().await.unwrap();
    assert_eq!(session.id(), "requested-id");
    assert!(!session.current().history().is_persistent());
    assert!(repo.list().unwrap().is_empty());

    session
        .fork_session(first_user, crate::ForkPosition::Before)
        .await
        .unwrap();
    assert!(!session.current().history().is_persistent());
    assert!(repo.list().unwrap().is_empty());

    session
        .new_session(pi_plugin::NewSessionOptions::default())
        .await
        .unwrap();
    assert!(!session.current().history().is_persistent());
    session.current().prompt("after new session").await.unwrap();
    assert!(repo.list().unwrap().is_empty());

    manager.shutdown().await.unwrap();
    assert!(repo.list().unwrap().is_empty());
}

#[tokio::test]
async fn pathless_ephemeral_and_custom_backend_sessions_coexist_without_filesystem_paths() {
    #[derive(Default)]
    struct RecordingBackend {
        materialized: bool,
        lines: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl crate::SessionJournalBackend for RecordingBackend {
        fn append_mutations(
            &mut self,
            mutations: &[crate::SessionMutation],
        ) -> Result<(), crate::HistoryError> {
            let encoded_lines = crate::encode_mutations_jsonl(mutations)?;
            let chunk = std::str::from_utf8(&encoded_lines).unwrap();
            self.lines
                .lock()
                .unwrap()
                .extend(chunk.lines().map(str::to_owned));
            Ok(())
        }

        fn materialize(
            &mut self,
            header: &crate::SessionHeader,
        ) -> Result<bool, crate::HistoryError> {
            if self.materialized {
                return Ok(false);
            }
            self.materialized = true;
            self.lines
                .lock()
                .unwrap()
                .insert(0, serde_json::to_string(header).unwrap());
            Ok(true)
        }

        fn is_materialized(&self) -> bool {
            self.materialized
        }
    }

    let manager = test_manager_with_turns([
        ScriptedTurn::Text("first".into()),
        ScriptedTurn::Text("second".into()),
        ScriptedTurn::Text("persisted".into()),
    ]);
    let first = manager
        .create_session(CreateSessionOptions::ephemeral())
        .await
        .unwrap();
    let second = manager
        .create_session(CreateSessionOptions::ephemeral())
        .await
        .unwrap();
    assert_ne!(first.id(), second.id());
    assert!(first.storage_key().is_none());
    assert!(first.session_file().is_none());
    assert!(!first.current().history().is_persistent());

    first.current().prompt("hello 1").await.unwrap();
    second.current().prompt("hello 2").await.unwrap();
    assert_eq!(
        first.current().history().load().unwrap().messages().len(),
        2
    );
    assert_eq!(
        second.current().history().load().unwrap().messages().len(),
        2
    );

    let recorded = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let lines_for_factory = Arc::clone(&recorded);
    let custom = manager
        .create_session(CreateSessionOptions::backend(move || {
            Ok(RecordingBackend {
                materialized: false,
                lines: Arc::clone(&lines_for_factory),
            })
        }))
        .await
        .unwrap();
    assert!(custom.current().history().is_persistent());
    assert!(!custom.current().history().is_materialized());
    custom.current().prompt("persist me").await.unwrap();
    assert!(custom.current().history().is_materialized());
    assert!(
        custom
            .current()
            .history()
            .materialized_file_path()
            .is_none()
    );
    assert!(recorded.lock().unwrap().len() >= 3);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelling_launch_before_readiness_stops_the_unclaimed_child() {
    use std::future::Future;
    use std::task::Poll;

    let repo = InMemorySessionRepository::new();
    let manager = test_manager_with_repo(&repo, [ScriptedTurn::WaitForAbort]);
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("owner").unwrap(),
        ))
        .await
        .unwrap();
    let child = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("child").unwrap(),
        ))
        .await
        .unwrap();
    let id = pi_plugin::IsolatedSessionId::new(child.registration_id().to_string());
    let mut launch = Box::pin(manager.inner.isolated_sessions.launch(
        owner.registration_id().to_string(),
        child.clone(),
        CustomMessageContent::Text("wait".into()),
    ));
    std::future::poll_fn(|context| {
        assert!(launch.as_mut().poll(context).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(launch);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        owner.wait_for_isolated_session(&id),
    )
    .await
    .unwrap();
    assert!(result.is_err());
    assert!(!child.current().runtime().agent().is_running());
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn fresh_isolated_session_runs_without_replacing_its_owner() {
    let repo = InMemorySessionRepository::new();
    let manager = test_manager_with_repo(&repo, [text_turn_with_usage("isolated answer", 37)]);
    let owner_key = InMemorySessionRepository::storage_key_for("primary");
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("primary").unwrap(),
        ))
        .await
        .unwrap();
    let owner_id = owner.id();
    let owner_leaf = owner.current().store().leaf_id();

    let isolated_id = owner
        .launch_isolated_session(IsolatedSessionRequest::new(CustomMessageContent::Text(
            "inspect independently".to_string(),
        )))
        .await
        .unwrap();
    let outcome = owner.wait_for_isolated_session(&isolated_id).await.unwrap();

    assert_eq!(owner.id(), owner_id);
    assert_eq!(owner.storage_key().as_deref(), Some(owner_key.as_str()));
    assert_eq!(owner.current().store().leaf_id(), owner_leaf);
    assert!(!owner.current().runtime().agent().is_running());
    assert!(!outcome.aborted);
    assert_eq!(outcome.usage.total_tokens, 37);
    assert!(outcome.messages.iter().any(|message| {
        matches!(message, Message::Assistant(assistant)
        if assistant.content.iter().any(|content| {
            matches!(content, ContentBlock::Text(text) if text.text == "isolated answer")
        }))
    }));
    let child = manager
        .sessions()
        .into_iter()
        .find(|session| session.registration_id() == isolated_id.as_str())
        .unwrap();
    assert_eq!(outcome.session_id, child.id());
    let observed = owner.observe_isolated_session(&isolated_id).unwrap();
    let usage = observed.usage_snapshot().unwrap();
    assert_eq!(usage.usage.total_tokens, 37);
    assert!(usage.context_tokens.is_some());
    assert_eq!(
        owner.current().runtime().execution_origin(),
        pi_plugin::SessionExecutionOrigin::User
    );
    assert_eq!(
        child.current().runtime().execution_origin(),
        pi_plugin::SessionExecutionOrigin::Subagent
    );
    child.reload().await.unwrap();
    assert_eq!(
        child.current().runtime().execution_origin(),
        pi_plugin::SessionExecutionOrigin::Subagent
    );
    let grandchild_id = child
        .launch_isolated_session(IsolatedSessionRequest::new(CustomMessageContent::Text(
            "nested inspection".into(),
        )))
        .await
        .unwrap();
    child
        .wait_for_isolated_session(&grandchild_id)
        .await
        .unwrap();
    let grandchild = manager
        .sessions()
        .into_iter()
        .find(|session| session.registration_id() == grandchild_id.as_str())
        .unwrap();
    assert_eq!(
        grandchild.current().runtime().execution_origin(),
        pi_plugin::SessionExecutionOrigin::Subagent
    );
    assert_eq!(
        owner.current().runtime().execution_origin(),
        pi_plugin::SessionExecutionOrigin::User
    );
    let child_key = child.storage_key().unwrap();
    assert!(child_key.starts_with(&format!("{owner_key}/isolated/")));
    assert!(child.current().history().is_materialized());
    assert!(repo.open(&child_key).is_ok());
    assert!(!owner.current().history().is_materialized());
    assert!(repo.open(&owner_key).is_err());

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn isolated_session_reuses_identity_across_turns_and_reports_usage_deltas() {
    let repo = InMemorySessionRepository::new();
    let manager = test_manager_with_repo(
        &repo,
        [
            text_turn_with_usage("first answer", 11),
            text_turn_with_usage("follow-up answer", 7),
        ],
    );
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("primary").unwrap(),
        ))
        .await
        .unwrap();
    let id = owner
        .launch_isolated_session(IsolatedSessionRequest::new(CustomMessageContent::Text(
            "first task".into(),
        )))
        .await
        .unwrap();
    let first = owner.wait_for_isolated_session(&id).await.unwrap();
    assert_eq!(first.usage.total_tokens, 11);

    let message = owner
        .send_to_isolated_session(&id, CustomMessageContent::Text("mailbox context".into()))
        .unwrap();
    assert_eq!(
        message.accepted_as,
        pi_plugin::IsolatedMessageDelivery::Mailbox
    );
    let custom = owner
        .send_custom_to_isolated_session(
            &id,
            CustomMessageInput {
                custom_type: "agent_message".into(),
                content: CustomMessageContent::Text("typed mailbox context".into()),
                display: true,
                details: Some(crate::test_raw_json(
                    serde_json::json!({"sourceRecordId":"event-1"}),
                )),
            },
        )
        .unwrap();
    assert_eq!(
        custom.accepted_as,
        pi_plugin::IsolatedMessageDelivery::Mailbox
    );
    let follow_up = owner
        .follow_up_isolated_session(
            &id,
            CustomMessageContent::Text("continue in the same session".into()),
        )
        .await
        .unwrap();
    assert!(follow_up.started);
    assert_ne!(follow_up.turn_id.as_str(), id.as_str());
    let second = owner
        .isolated_session_turn_waiter(&id, &follow_up.turn_id)
        .unwrap()
        .await
        .unwrap();
    assert_eq!(second.session_id, first.session_id);
    assert_eq!(second.usage.total_tokens, 7);
    assert!(second.messages.iter().any(|message| {
        matches!(message, Message::Assistant(assistant)
        if assistant.content.iter().any(|content| {
            matches!(content, ContentBlock::Text(text) if text.text == "follow-up answer")
        }))
    }));
    let child = manager
        .sessions()
        .into_iter()
        .find(|session| session.registration_id() == id.as_str())
        .unwrap();
    let document = child.current().store().load().unwrap();
    let context = document.context().unwrap();
    assert!(format!("{:?}", context.messages).contains("mailbox context"));
    let context = format!("{:?}", context.messages);
    assert!(context.contains("typed mailbox context"));
    assert!(context.contains("event-1"));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn isolated_initial_state_is_applied_without_mutating_the_owner() {
    let repo = InMemorySessionRepository::new();
    let manager = test_manager_with_repo(&repo, [ScriptedTurn::WaitForAbort]);
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("primary").unwrap(),
        ))
        .await
        .unwrap();
    let owner_state = owner.current().runtime().agent().state();
    let isolated_id = owner
        .launch_isolated_session(
            IsolatedSessionRequest::new(CustomMessageContent::Text("inspect".to_string())).options(
                IsolatedSessionOptions {
                    active_tools: Some(Vec::new()),
                    model: Some(ModelSelection::new("scripted", "child-model")),
                    thinking_level: Some(pi_core::ThinkingLevel::High),
                    ..IsolatedSessionOptions::default()
                },
            ),
        )
        .await
        .unwrap();
    let child = manager
        .sessions()
        .into_iter()
        .find(|session| session.registration_id() == isolated_id.as_str())
        .unwrap();
    let child_state = child.current().runtime().agent().state();

    assert_eq!(child_state.model_id, ModelId::new("child-model"));
    assert_eq!(child_state.thinking_level, pi_core::ThinkingLevel::High);
    assert!(child_state.active_tools.is_empty());
    let child_context = child.current().store().load().unwrap().context().unwrap();
    assert_eq!(
        child_context.model,
        Some(crate::SessionModel {
            provider: ProviderId::new("scripted"),
            model_id: ModelId::new("child-model"),
        })
    );
    assert_eq!(child_context.thinking_level, "high");
    assert_eq!(child_context.active_tool_names, Some(Vec::new()));
    let owner_after = owner.current().runtime().agent().state();
    assert_eq!(owner_after.provider_id, owner_state.provider_id);
    assert_eq!(owner_after.model_id, owner_state.model_id);
    assert_eq!(owner_after.thinking_level, owner_state.thinking_level);
    assert_eq!(owner_after.active_tools, owner_state.active_tools);

    owner.abort_isolated_session(&isolated_id).unwrap();
    owner.wait_for_isolated_session(&isolated_id).await.unwrap();
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn fork_context_rejects_an_unsaved_parent_before_creating_a_child() {
    let repo = InMemorySessionRepository::new();
    let manager = test_manager(&repo);
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("unsaved").unwrap(),
        ))
        .await
        .unwrap();
    let error = owner
        .launch_isolated_session(
            IsolatedSessionRequest::new(CustomMessageContent::Text("child task".into())).options(
                IsolatedSessionOptions {
                    context: pi_plugin::IsolatedContextMode::Fork,
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("cannot fork an unsaved session"));
    assert_eq!(manager.sessions().len(), 1);
    assert!(!owner.current().history().is_materialized());
    assert!(repo.list().unwrap().is_empty());
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn fork_turn_limit_keeps_recent_complete_turns_and_rejects_invalid_combinations() {
    let repo = InMemorySessionRepository::new();
    let manager = test_manager_with_repo(
        &repo,
        [
            ScriptedTurn::Text("answer one".into()),
            ScriptedTurn::Text("answer two".into()),
            ScriptedTurn::Text("answer three".into()),
            ScriptedTurn::Text("child answer".into()),
        ],
    );
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("parent").unwrap(),
        ))
        .await
        .unwrap();
    owner.current().prompt("user one").await.unwrap();
    owner.current().prompt("user two").await.unwrap();
    owner.current().prompt("user three").await.unwrap();

    let id = owner
        .launch_isolated_session(
            IsolatedSessionRequest::new(CustomMessageContent::Text("child task".into())).options(
                IsolatedSessionOptions {
                    context: pi_plugin::IsolatedContextMode::Fork,
                    fork_turns: Some(2),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    owner.wait_for_isolated_session(&id).await.unwrap();
    let child = manager
        .sessions()
        .into_iter()
        .find(|session| session.registration_id() == id.as_str())
        .unwrap();
    let inherited = child
        .current()
        .store()
        .load()
        .unwrap()
        .inherited_context()
        .unwrap()
        .unwrap();
    let inherited = serde_json::to_string(&inherited.messages).unwrap();
    assert!(!inherited.contains("user one"));
    assert!(!inherited.contains("answer one"));
    assert!(inherited.contains("user two"));
    assert!(inherited.contains("answer two"));
    assert!(inherited.contains("user three"));
    assert!(inherited.contains("answer three"));

    let before_count = manager.sessions().len();
    for options in [
        IsolatedSessionOptions {
            context: pi_plugin::IsolatedContextMode::Fresh,
            fork_turns: Some(1),
            ..Default::default()
        },
        IsolatedSessionOptions {
            context: pi_plugin::IsolatedContextMode::Fork,
            fork_turns: Some(0),
            ..Default::default()
        },
    ] {
        assert!(
            owner
                .launch_isolated_session(
                    IsolatedSessionRequest::new(CustomMessageContent::Text("invalid".into()))
                        .options(options)
                )
                .await
                .is_err()
        );
        assert_eq!(manager.sessions().len(), before_count);
    }
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn fork_point_excludes_later_compaction_and_rejects_invalid_sources() {
    let repo = InMemorySessionRepository::new();
    let manager = test_manager_with_repo(&repo, [ScriptedTurn::Text("answer".into())]);
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("parent").unwrap(),
        ))
        .await
        .unwrap();
    assert!(owner.current().isolated_fork_point().unwrap().is_none());
    owner.current().prompt("original history").await.unwrap();
    let fork_point = owner.current().isolated_fork_point().unwrap().unwrap();
    let expected = owner
        .current()
        .store()
        .load()
        .unwrap()
        .context()
        .unwrap()
        .messages;
    owner
        .current()
        .store()
        .append_session_record(crate::SessionEntry::Compaction(crate::CompactionEntry {
            first_kept_entry_id: None,
            from_hook: None,
            system_message: None,
            retained_entry_ids: Vec::new(),
            summary: "later context must not leak".into(),
            retained_tail: vec![],
            tokens_before: 10000,
            details: None,
            usage: None,
        }))
        .unwrap();
    let id = owner
        .launch_isolated_session(
            IsolatedSessionRequest::new(CustomMessageContent::Text("child task".into())).options(
                IsolatedSessionOptions {
                    context: pi_plugin::IsolatedContextMode::Fork,
                    fork_point: Some(fork_point.clone()),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    owner.wait_for_isolated_session(&id).await.unwrap();
    let child = manager
        .sessions()
        .into_iter()
        .find(|session| session.registration_id() == id.as_str())
        .unwrap();
    let document = child.current().store().load().unwrap();
    let inherited = document.inherited_context().unwrap().unwrap();
    assert_eq!(inherited.parent_session_id, owner.id());
    assert_eq!(
        inherited.parent_entry_id.as_deref(),
        Some(fork_point.parent_entry_id.as_str())
    );
    assert_eq!(inherited.messages, expected);
    assert!(
        document
            .entries
            .iter()
            .any(|record| record.id == inherited.snapshot_entry_id)
    );
    assert_eq!(
        serde_json::to_value(&document.context().unwrap().messages[..expected.len()]).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    let before_count = manager.sessions().len();
    for (mode, source) in [
        (pi_plugin::IsolatedContextMode::Fresh, fork_point.clone()),
        (
            pi_plugin::IsolatedContextMode::Fork,
            pi_plugin::IsolatedForkPoint {
                parent_session_id: "foreign".into(),
                ..fork_point.clone()
            },
        ),
        (
            pi_plugin::IsolatedContextMode::Fork,
            pi_plugin::IsolatedForkPoint {
                parent_entry_id: "missing".into(),
                ..fork_point
            },
        ),
    ] {
        assert!(
            owner
                .launch_isolated_session(
                    IsolatedSessionRequest::new(CustomMessageContent::Text("invalid".into()))
                        .options(IsolatedSessionOptions {
                            context: mode,
                            fork_point: Some(source),
                            ..Default::default()
                        })
                )
                .await
                .is_err()
        );
        assert_eq!(manager.sessions().len(), before_count);
    }
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn forked_context_survives_reload_without_importing_configuration_or_usage() {
    let repo = InMemorySessionRepository::new();
    let manager = test_manager_with_repo(&repo, [ScriptedTurn::Text("answer".into())]);
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("parent").unwrap(),
        ))
        .await
        .unwrap();
    owner.current().prompt("parent history").await.unwrap();
    let extension = crate::AgentMessage::custom(crate::test_raw_json(serde_json::json!({
        "role": "user", "content": [{"type": "text", "text": "retained user"},
            {"type": "image", "data": "aGVsbG8=", "mimeType": "image/png"}],
        "timestamp": 2, "futureExtension": {"preserve": true}
    })))
    .unwrap();
    owner
        .current()
        .store()
        .append_session_record(crate::SessionEntry::Compaction(crate::CompactionEntry {
            first_kept_entry_id: None,
            from_hook: None,
            system_message: None,
            retained_entry_ids: Vec::new(),
            summary: "parent compacted summary".into(),
            retained_tail: vec![extension.clone()],
            tokens_before: 10000,
            details: None,
            usage: None,
        }))
        .unwrap();
    let before = owner.current().store().load().unwrap();
    let expected = before.context().unwrap().messages;
    let id = owner
        .launch_isolated_session(
            IsolatedSessionRequest::new(CustomMessageContent::Text("child task".into())).options(
                IsolatedSessionOptions {
                    context: pi_plugin::IsolatedContextMode::Fork,
                    active_tools: Some(Vec::new()),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let outcome = owner.wait_for_isolated_session(&id).await.unwrap();
    assert_eq!(outcome.messages.len(), 2);
    let child = manager
        .sessions()
        .into_iter()
        .find(|session| session.registration_id() == id.as_str())
        .unwrap();
    let document = child.current().store().load().unwrap();
    assert_eq!(
        serde_json::to_value(&document.context().unwrap().messages[..expected.len()]).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    assert_eq!(document.messages().len(), 2);
    let seed_entry = document.entries.iter().find(|record| matches!(record.entry.as_ref(), crate::SessionEntry::Custom(custom) if custom.custom_type == crate::history::ISOLATED_CONTEXT_TYPE)).unwrap();
    assert!(crate::session_entry_usage(&seed_entry.entry).is_none());
    let child_history = child.current().runtime().agent().state().messages;
    child.reload().await.unwrap();
    assert_eq!(
        child.current().runtime().agent().state().messages,
        child_history
    );
    assert!(
        child
            .current()
            .runtime()
            .agent()
            .state()
            .active_tools
            .is_empty()
    );
    assert_eq!(
        owner.current().store().load().unwrap().entries,
        before.entries
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn isolated_tools_cannot_exceed_the_calling_session_ceiling() {
    let repo = InMemorySessionRepository::new();
    let manager = test_manager(&repo);
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("primary").unwrap(),
        ))
        .await
        .unwrap();
    let error = owner
        .launch_isolated_session(
            IsolatedSessionRequest::new(CustomMessageContent::Text("inspect".to_string())).options(
                IsolatedSessionOptions {
                    active_tools: Some(vec!["write".to_string()]),
                    ..IsolatedSessionOptions::default()
                },
            ),
        )
        .await
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("not active in the calling session")
    );
    assert_eq!(manager.sessions().len(), 1);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn isolated_session_abort_finishes_with_an_aborted_outcome() {
    let repo = InMemorySessionRepository::new();
    let manager = test_manager_with_repo(&repo, [ScriptedTurn::WaitForAbort]);
    let owner_key = InMemorySessionRepository::storage_key_for("primary");
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("primary").unwrap(),
        ))
        .await
        .unwrap();
    let isolated_id = owner
        .launch_isolated_session(IsolatedSessionRequest::new(CustomMessageContent::Text(
            "wait".to_string(),
        )))
        .await
        .unwrap();
    owner.abort_isolated_session(&isolated_id).unwrap();
    let outcome = owner.wait_for_isolated_session(&isolated_id).await.unwrap();

    assert!(outcome.aborted);
    assert_eq!(owner.storage_key().as_deref(), Some(owner_key.as_str()));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn isolated_control_is_owner_scoped_and_closed_owners_cannot_launch() {
    let repo = InMemorySessionRepository::new();
    let manager = test_manager_with_repo(&repo, [ScriptedTurn::WaitForAbort]);
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("primary").unwrap(),
        ))
        .await
        .unwrap();
    let other = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("other").unwrap(),
        ))
        .await
        .unwrap();
    let isolated_id = owner
        .launch_isolated_session(IsolatedSessionRequest::new(CustomMessageContent::Text(
            "wait".to_string(),
        )))
        .await
        .unwrap();

    let observation = owner.observe_isolated_session(&isolated_id).unwrap();
    assert_eq!(observation.isolated_id(), &isolated_id);
    assert_eq!(
        observation.env().metadata_entries().count(),
        owner.current().catalog().env().metadata_entries().count()
    );
    assert!(!observation.session_id().is_empty());
    assert!(observation.snapshot().agent.is_running);
    let subscription = observation.subscribe();
    assert!(subscription.snapshot.revision <= observation.snapshot().revision);

    assert!(other.abort_isolated_session(&isolated_id).is_err());
    assert!(other.observe_isolated_session(&isolated_id).is_err());
    let foreign_wait = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        other.wait_for_isolated_session(&isolated_id),
    )
    .await
    .expect("ownership rejection must not wait for the child");
    assert!(foreign_wait.is_err());

    owner.abort_isolated_session(&isolated_id).unwrap();
    assert!(
        owner
            .wait_for_isolated_session(&isolated_id)
            .await
            .unwrap()
            .aborted
    );
    manager.close_session(&owner).await.unwrap();
    assert!(matches!(
        owner
            .launch_isolated_session(IsolatedSessionRequest::new(CustomMessageContent::Text(
                "orphan".to_string()
            ),))
            .await,
        Err(MultiSessionManagerError::UnknownSession)
    ));

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn closing_an_owner_closes_its_isolated_sessions() {
    let repo = InMemorySessionRepository::new();
    let manager = test_manager_with_repo(&repo, [ScriptedTurn::WaitForAbort]);
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("primary").unwrap(),
        ))
        .await
        .unwrap();
    let isolated_id = owner
        .launch_isolated_session(IsolatedSessionRequest::new(CustomMessageContent::Text(
            "wait".to_string(),
        )))
        .await
        .unwrap();
    let child = manager
        .sessions()
        .into_iter()
        .find(|session| session.registration_id() == isolated_id.as_str())
        .unwrap();

    manager.close_session(&owner).await.unwrap();

    assert!(owner.current().is_closed());
    assert!(child.current().is_closed());
    assert!(manager.sessions().is_empty());
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn manager_owns_multiple_sessions_and_closes_them() {
    let repo = InMemorySessionRepository::new();
    let manager = test_manager(&repo);
    let first = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("first").unwrap(),
        ))
        .await
        .unwrap();
    let second = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("second").unwrap(),
        ))
        .await
        .unwrap();

    assert_ne!(first.id(), second.id());
    assert_eq!(manager.sessions().len(), 2);

    manager.close_session(&first).await.unwrap();
    assert!(first.current().is_closed());
    assert!(matches!(
        first.reload().await,
        Err(MultiSessionManagerError::UnknownSession)
    ));
    assert!(!second.current().is_closed());
    assert_eq!(manager.sessions().len(), 1);

    manager.shutdown().await.unwrap();
    assert!(second.current().is_closed());
    assert!(manager.sessions().is_empty());
    assert!(matches!(
        manager
            .create_session(CreateSessionOptions::backend_spec(
                repo.create_backend_spec("third").unwrap(),
            ))
            .await,
        Err(MultiSessionManagerError::Closed)
    ));
}

#[tokio::test]
async fn weak_session_handle_does_not_keep_the_manager_or_session_alive() {
    let repo = InMemorySessionRepository::new();
    let manager = test_manager(&repo);
    let session = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("session").unwrap(),
        ))
        .await
        .unwrap();
    let weak = session.downgrade();

    assert_eq!(weak.upgrade().unwrap().id(), session.id());
    drop(session);
    drop(manager);

    assert!(weak.upgrade().is_none());
}

#[tokio::test]
async fn opening_an_active_path_reuses_its_handle() {
    let repo = InMemorySessionRepository::new();
    let key = InMemorySessionRepository::storage_key_for("session");
    let manager = test_manager(&repo);
    let created = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("session").unwrap(),
        ))
        .await
        .unwrap();
    created.current().store().materialize().unwrap();

    let opened = manager
        .open_session(&key, Default::default())
        .await
        .unwrap();

    assert_eq!(created.registration_id, opened.registration_id);
    assert_eq!(manager.sessions().len(), 1);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn opening_a_preloaded_log_preserves_the_replayed_snapshot() {
    let repo = InMemorySessionRepository::new();
    let store = repo
        .create_store(crate::SessionHeader::new("preloaded-session"))
        .unwrap();
    let key = store.storage_key().unwrap().to_owned();
    let entry_id = store
        .append_custom_entry(
            "preloaded",
            Some(crate::test_raw_json(serde_json::json!({ "ready": true }))),
        )
        .unwrap();
    drop(store);

    let replayed = repo.open(&key).unwrap();
    let manager = test_manager(&repo);
    let opened = manager
        .open_session(
            SessionSource::Store(replayed),
            OpenSessionOptions {
                generation_overlay: SessionGenerationOverlay::new()
                    .with_execution_origin(pi_plugin::SessionExecutionOrigin::Subagent),
            },
        )
        .await
        .unwrap();

    assert_eq!(opened.id(), "preloaded-session");
    assert_eq!(opened.storage_key().as_deref(), Some(key.as_str()));
    assert_eq!(
        opened.current().catalog().execution_origin(),
        pi_plugin::SessionExecutionOrigin::Subagent
    );
    let document = opened.current().store().load().unwrap();
    assert!(document.entries.iter().any(|entry| entry.id == entry_id));
    manager.shutdown().await.unwrap();
}

async fn assert_cancelled_managed_replacement_finishes(phase: ReplacementPause) {
    let repo = InMemorySessionRepository::new();
    let gates = ReplacementGates::default();
    let manager = MultiSessionManager::new(GatedGenerationFactory(gates.clone()));
    let original_key = InMemorySessionRepository::storage_key_for("original");
    let replacement_key = InMemorySessionRepository::storage_key_for("replacement");
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("original").unwrap(),
        ))
        .await
        .unwrap();
    let original = owner.current();
    let mut replacements = owner.subscribe();

    gates.pause_at(phase);
    let replacement = tokio::spawn({
        let owner = owner.clone();
        let spec = repo.create_backend_spec("replacement").unwrap();
        async move {
            owner
                .replace_session(CreateSessionOptions::backend_spec(spec))
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), gates.entered.notified())
        .await
        .expect("replacement did not reach the requested pause");

    replacement.abort();
    assert!(replacement.await.unwrap_err().is_cancelled());
    assert_eq!(owner.storage_key().as_deref(), Some(original_key.as_str()));

    let mut contender = tokio::spawn({
        let manager = manager.clone();
        let spec = repo.create_backend_spec("replacement").unwrap();
        async move {
            manager
                .create_session(CreateSessionOptions::backend_spec(spec))
                .await
        }
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut contender)
            .await
            .is_err(),
        "the replacement must retain the manager path guard after caller cancellation"
    );

    gates.resume();
    tokio::time::timeout(std::time::Duration::from_secs(2), replacements.changed())
        .await
        .expect("detached replacement did not publish")
        .unwrap();
    assert_eq!(
        owner.storage_key().as_deref(),
        Some(replacement_key.as_str())
    );
    assert!(original.is_closed());
    assert!(!owner.current().is_closed());

    let contender_result = tokio::time::timeout(std::time::Duration::from_secs(2), contender)
        .await
        .expect("path contender remained blocked after publication")
        .unwrap();
    let error = match contender_result {
        Ok(_) => panic!("path contender unexpectedly acquired the replacement path"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        MultiSessionManagerError::SessionAlreadyActive(active_key) if active_key == replacement_key
    ));
    assert_eq!(manager.sessions().len(), 1);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn close_cancels_activated_unpublished_replacement_without_publishing_candidate() {
    let repo = InMemorySessionRepository::new();
    let gates = ReplacementGates::default();
    let manager = MultiSessionManager::new(GatedGenerationFactory(gates.clone()));
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("session").unwrap(),
        ))
        .await
        .unwrap();
    let original = owner.current();
    gates.activation_committed.store(false, Ordering::Release);
    gates.pause_at(ReplacementPause::Start);
    let reload = tokio::spawn({
        let owner = owner.clone();
        async move { owner.reload().await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), gates.entered.notified())
        .await
        .expect("replacement did not enter session_start");

    assert!(gates.activation_committed.load(Ordering::Acquire));
    assert!(Arc::ptr_eq(&original, &owner.current()));
    assert!(original.is_closed());
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        manager.close_session(&owner),
    )
    .await
    .expect("close must cancel an activated but unpublished replacement")
    .unwrap();
    assert!(matches!(
        reload.await.unwrap(),
        Err(MultiSessionManagerError::Session(SessionError::Closed))
    ));
    assert!(Arc::ptr_eq(&original, &owner.current()));
    assert!(owner.current().is_closed());
    assert!(manager.sessions().is_empty());
    assert_eq!(gates.shutdowns.load(Ordering::Acquire), 1);
    gates.resume();
}

#[tokio::test]
async fn manager_gate_serializes_replacements_before_runtime_snapshot() {
    let repo = InMemorySessionRepository::new();
    let gates = ReplacementGates::default();
    let manager = MultiSessionManager::new(GatedGenerationFactory(gates.clone()));
    let replacement_key = InMemorySessionRepository::storage_key_for("replacement");
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("original").unwrap(),
        ))
        .await
        .unwrap();

    gates.pause_at(ReplacementPause::Prepare);
    let first = tokio::spawn({
        let owner = owner.clone();
        let spec = repo.create_backend_spec("replacement").unwrap();
        async move {
            owner
                .replace_session(CreateSessionOptions::backend_spec(spec))
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), gates.entered.notified())
        .await
        .expect("first replacement did not enter preparation");

    let mut second = tokio::spawn({
        let owner = owner.clone();
        async move { owner.reload().await }
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut second)
            .await
            .is_err(),
        "a second replacement must wait before capturing the runtime session"
    );

    gates.resume();
    assert_eq!(
        first.await.unwrap().unwrap(),
        AgentSessionReplacement::Replaced
    );
    second.await.unwrap().unwrap();
    assert_eq!(
        owner.storage_key().as_deref(),
        Some(replacement_key.as_str())
    );
    assert!(!owner.current().is_closed());
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelling_managed_replacement_during_prepare_still_publishes_it() {
    assert_cancelled_managed_replacement_finishes(ReplacementPause::Prepare).await;
}

#[tokio::test]
async fn cancelling_managed_replacement_during_shutdown_still_publishes_it() {
    assert_cancelled_managed_replacement_finishes(ReplacementPause::Shutdown).await;
}

#[tokio::test]
async fn cancelling_managed_replacement_during_start_still_publishes_it() {
    assert_cancelled_managed_replacement_finishes(ReplacementPause::Start).await;
}

#[tokio::test]
async fn cancelling_managed_acquisition_during_start_still_registers_it() {
    let repo = InMemorySessionRepository::new();
    let gates = ReplacementGates::default();
    gates.pause_at(ReplacementPause::Start);
    let manager = MultiSessionManager::new(GatedGenerationFactory(gates.clone()));
    let key = InMemorySessionRepository::storage_key_for("session");

    let acquisition = tokio::spawn({
        let manager = manager.clone();
        let spec = repo.create_backend_spec("session").unwrap();
        async move {
            manager
                .create_session(CreateSessionOptions::backend_spec(spec))
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), gates.entered.notified())
        .await
        .expect("acquisition did not reach session_start");
    assert!(gates.activation_committed.load(Ordering::Acquire));
    assert!(manager.sessions().is_empty());

    acquisition.abort();
    let cancellation = match acquisition.await {
        Err(error) => error,
        Ok(_) => panic!("acquisition caller unexpectedly completed"),
    };
    assert!(cancellation.is_cancelled());

    let mut contender = tokio::spawn({
        let manager = manager.clone();
        let spec = repo.create_backend_spec("session").unwrap();
        async move {
            manager
                .create_session(CreateSessionOptions::backend_spec(spec))
                .await
        }
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut contender)
            .await
            .is_err(),
        "the acquisition must retain the manager lifecycle guard after caller cancellation"
    );

    gates.resume();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        gates.registered.notified(),
    )
    .await
    .expect("detached acquisition did not register");
    let sessions = manager.sessions();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].storage_key().as_deref(), Some(key.as_str()));
    assert!(!sessions[0].current().is_closed());

    let contender_result = tokio::time::timeout(std::time::Duration::from_secs(2), contender)
        .await
        .expect("path contender remained blocked after registration")
        .unwrap();
    let error = match contender_result {
        Ok(_) => panic!("path contender unexpectedly acquired the registered path"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        MultiSessionManagerError::SessionAlreadyActive(active_key) if active_key == key
    ));
    manager.shutdown().await.unwrap();
}

async fn assert_cancelled_isolated_acquisition_closes_unclaimed_child(phase: ReplacementPause) {
    let repo = InMemorySessionRepository::new();
    let gates = ReplacementGates::default();
    let manager = MultiSessionManager::new(GatedGenerationFactory(gates.clone()));
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("owner").unwrap(),
        ))
        .await
        .unwrap();
    // Consume the owner's registration notification so the next one
    // belongs to the candidate child.
    gates.registered.notified().await;
    gates.activation_committed.store(false, Ordering::Release);
    gates.pause_at(phase);

    let launch = tokio::spawn({
        let owner = owner.clone();
        async move {
            owner
                .launch_isolated_session(IsolatedSessionRequest::new(CustomMessageContent::Text(
                    "inspect".to_string(),
                )))
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), gates.entered.notified())
        .await
        .expect("isolated acquisition did not reach the requested pause");
    assert_eq!(
        gates.activation_committed.load(Ordering::Acquire),
        phase == ReplacementPause::Start
    );
    assert_eq!(manager.sessions().len(), 1);

    launch.abort();
    assert!(launch.await.unwrap_err().is_cancelled());
    gates.resume();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        gates.registered.notified(),
    )
    .await
    .expect("detached child acquisition did not register before cleanup");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while gates.shutdowns.load(Ordering::Acquire) != 1 || manager.sessions().len() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("unclaimed isolated child was not closed");
    assert_eq!(
        manager.sessions()[0].registration_id(),
        owner.registration_id()
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelling_isolated_acquisition_during_prepare_closes_the_unclaimed_child() {
    assert_cancelled_isolated_acquisition_closes_unclaimed_child(ReplacementPause::Prepare).await;
}

#[tokio::test]
async fn cancelling_isolated_acquisition_during_start_closes_the_unclaimed_child() {
    assert_cancelled_isolated_acquisition_closes_unclaimed_child(ReplacementPause::Start).await;
}

#[tokio::test]
async fn owner_close_rewalks_tree_after_inflight_isolated_acquisition_registers() {
    let repo = InMemorySessionRepository::new();
    let gates = ReplacementGates::default();
    let manager = MultiSessionManager::new(GatedGenerationFactory(gates.clone()));
    let owner = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("owner").unwrap(),
        ))
        .await
        .unwrap();
    // Consume the owner's registration so the next notification belongs to
    // the child that is not visible to the pre-gate close-tree walk.
    gates.registered.notified().await;
    gates.activation_committed.store(false, Ordering::Release);
    gates.pause_at(ReplacementPause::Start);

    let launch = tokio::spawn({
        let owner = owner.clone();
        async move {
            owner
                .launch_isolated_session(IsolatedSessionRequest::new(CustomMessageContent::Text(
                    "inspect".to_string(),
                )))
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), gates.entered.notified())
        .await
        .expect("isolated acquisition did not enter session_start");
    assert_eq!(manager.sessions().len(), 1);

    let mut close = tokio::spawn({
        let manager = manager.clone();
        let owner = owner.clone();
        async move { manager.close_session(&owner).await }
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut close)
            .await
            .is_err(),
        "owner close must wait for the in-flight child acquisition"
    );

    gates.resume();
    tokio::time::timeout(std::time::Duration::from_secs(2), launch)
        .await
        .expect("isolated acquisition did not finish after session_start resumed")
        .unwrap()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), close)
        .await
        .expect("owner close did not rewalk the registered child under the lifecycle gate")
        .unwrap()
        .unwrap();

    assert!(owner.current().is_closed());
    assert!(manager.sessions().is_empty());
    let sibling = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("sibling").unwrap(),
        ))
        .await
        .expect("tree close must leave the manager open");
    manager.close_session(&sibling).await.unwrap();
}

#[tokio::test]
async fn transition_rejects_a_path_owned_by_another_handle() {
    let repo = InMemorySessionRepository::new();
    let first_key = InMemorySessionRepository::storage_key_for("first");
    let second_key = InMemorySessionRepository::storage_key_for("second");
    let manager = test_manager(&repo);
    let first = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("first").unwrap(),
        ))
        .await
        .unwrap();
    let _second = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("second").unwrap(),
        ))
        .await
        .unwrap();

    let error = first.resume_session(&second_key).await.unwrap_err();

    assert!(matches!(
        error,
        MultiSessionManagerError::SessionAlreadyActive(active_key) if active_key == second_key
    ));
    assert_eq!(first.storage_key().as_deref(), Some(first_key.as_str()));
    manager.shutdown().await.unwrap();
}
