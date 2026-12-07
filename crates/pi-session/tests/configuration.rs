use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pi_agent::AgentOptions;
use pi_core::{
    Environment, ModelId, ModelSpec, PluginId, ProviderId, ResponseMetadata, StopReason,
    StreamEvent, ThinkingLevel, Usage,
};
use pi_plugin::{ProviderPlugin, ProviderRegisterContext};
use pi_runtime::{
    PiRuntime, PiRuntimeBuilder, PreparedSystemPrompt, PromptContext, PromptOutput, SystemPrompt,
};
use pi_session::{
    ActiveToolsEntry, AgentSession, AgentSessionEvent, AgentSessionOptions, AgentSessionSnapshot,
    CompactionSettings, HistoryError, InMemorySessionRepository, LoadedSessionJournal,
    ModelChangeEntry, MultiSessionManager, PreparedSessionGeneration, RepositorySessionFactory,
    SessionDocument, SessionEntry, SessionError, SessionGenerationRequest, SessionHeader,
    SessionJournalBackend, SessionMutation, SessionRepository, SessionStore, ThinkingLevelEntry,
    encode_session_jsonl,
};
use pi_test_support::{ScriptedProviderPlugin, ScriptedTurn, TestToolsPlugin};
use serde_json::json;

struct ConfigurationCatalog;

#[pi_plugin::provider_plugin]
impl ProviderPlugin for ConfigurationCatalog {
    fn id(&self) -> PluginId {
        PluginId::new("configuration-catalog")
    }

    fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
        let mut reasoning = ModelSpec::new("scripted", "reasoning", "Reasoning", "scripted");
        reasoning.reasoning = true;
        context.register_model(reasoning)?;
        context.register_model(ModelSpec::new("scripted", "plain", "Plain", "scripted"))
    }
}

fn runtime_builder(provider: ScriptedProviderPlugin) -> PiRuntimeBuilder {
    PiRuntime::builder()
        .provider(provider)
        .provider(ConfigurationCatalog)
        .plugin(TestToolsPlugin::new())
        .agent_options(AgentOptions {
            model_id: ModelId::new("reasoning"),
            thinking_level: ThinkingLevel::High,
            active_tools: vec!["echo".into()],
            ..AgentOptions::default()
        })
        .system_prompt(SystemPrompt::dynamic(|_: &Environment| {
            Ok(PreparedSystemPrompt::new(|context: PromptContext<'_>| {
                let tools = context
                    .active_tools
                    .iter()
                    .map(|tool| tool.name.as_str())
                    .collect::<Vec<_>>();
                if tools.contains(&"fail") {
                    return Err("fixture prompt rendering failed".into());
                }
                Ok(PromptOutput {
                    system_prompt: tools.join(","),
                    options: Some(Arc::from(
                        serde_json::value::to_raw_value(&json!({ "tools": tools })).unwrap(),
                    )),
                    ..Default::default()
                })
            }))
        }))
}

fn options() -> AgentSessionOptions {
    AgentSessionOptions::default().compaction(CompactionSettings {
        enabled: false,
        ..CompactionSettings::default()
    })
}

fn saved_log(repo: &InMemorySessionRepository, id: &str) {
    let log = repo.create_store(SessionHeader::new(id)).unwrap();
    log.append_batch([
        SessionEntry::ModelChange(ModelChangeEntry {
            provider: ProviderId::new("scripted"),
            model_id: ModelId::new("reasoning"),
        }),
        SessionEntry::ThinkingLevelChange(ThinkingLevelEntry {
            thinking_level: "high".into(),
        }),
        SessionEntry::ActiveToolsChange(ActiveToolsEntry {
            active_tool_names: vec!["echo".into()],
        }),
    ])
    .unwrap();
}

#[tokio::test]
async fn initial_tool_selection_survives_resume_without_a_synthetic_history_change() {
    let repo = InMemorySessionRepository::new();
    for (name, selected) in [("empty", vec![]), ("selected", vec!["delay".to_string()])] {
        let runtime = runtime_builder(ScriptedProviderPlugin::scripted([ScriptedTurn::Events(
            vec![
                StreamEvent::Start {
                    metadata: ResponseMetadata::new(
                        ProviderId::new("scripted"),
                        ModelId::new("reasoning"),
                        "scripted",
                        1,
                    ),
                },
                StreamEvent::TextStart { content_index: 0 },
                StreamEvent::TextDelta {
                    content_index: 0,
                    delta: "done".into(),
                },
                StreamEvent::TextEnd {
                    content_index: 0,
                    text_signature: None,
                },
                StreamEvent::Done {
                    reason: StopReason::Stop,
                    usage: Usage::default(),
                },
            ],
        )]))
        .build()
        .unwrap();
        runtime.set_active_tools(selected.clone()).unwrap();
        let session = AgentSession::create_with_spec(
            runtime,
            repo.create_backend_spec(name).unwrap(),
            options(),
        )
        .await
        .unwrap();
        let initial = session.history().load().unwrap();
        assert_eq!(
            initial.entries.len(),
            2,
            "new history contains only initial model and thinking selections"
        );
        assert!(
            initial
                .entries
                .iter()
                .all(|record| !matches!(record.entry.as_ref(), SessionEntry::ActiveToolsChange(_)))
        );
        assert_eq!(
            initial.context().unwrap().active_tool_names,
            Some(selected.clone())
        );
        assert!(
            !session.history().is_materialized(),
            "initial configuration keeps persistence lazy"
        );

        session.prompt("hello").await.unwrap();
        let before = session.history().load().unwrap();
        session.shutdown().await;
        let runtime = runtime_builder(ScriptedProviderPlugin::scripted([]))
            .build()
            .unwrap();
        assert_eq!(runtime.active_tools(), ["echo"]);
        let resumed = AgentSession::open_store(runtime, repo.open(name).unwrap(), options())
            .await
            .unwrap();
        assert_eq!(resumed.snapshot().agent.active_tools, selected);
        let after = resumed.history().load().unwrap();
        assert_eq!(
            after.entries, before.entries,
            "resume adds no redundant change"
        );
        assert_eq!(after.context().unwrap().active_tool_names, Some(selected));
        resumed.shutdown().await;
    }
}

struct Observation {
    snapshot: AgentSessionSnapshot,
    document: Arc<SessionDocument>,
    prompt_options: Option<String>,
}

impl Observation {
    fn capture(session: &AgentSession) -> Self {
        Self {
            snapshot: session.snapshot(),
            document: session.history().shared_document().unwrap(),
            prompt_options: session
                .catalog()
                .prompt_options()
                .map(|options| options.get().to_string()),
        }
    }

    fn assert_unchanged(&self, session: &AgentSession) {
        let current = session.snapshot();
        assert_eq!(current.revision, self.snapshot.revision);
        assert_eq!(
            current.agent.system_prompt,
            self.snapshot.agent.system_prompt
        );
        assert_eq!(current.agent.provider_id, self.snapshot.agent.provider_id);
        assert_eq!(current.agent.model_id, self.snapshot.agent.model_id);
        assert_eq!(
            current.agent.thinking_level,
            self.snapshot.agent.thinking_level
        );
        assert_eq!(current.agent.active_tools, self.snapshot.agent.active_tools);
        assert!(Arc::ptr_eq(
            &current.agent.messages,
            &self.snapshot.agent.messages
        ));
        assert_eq!(
            session
                .catalog()
                .prompt_options()
                .map(|options| options.get().to_string()),
            self.prompt_options
        );
        assert!(Arc::ptr_eq(
            &session.history().shared_document().unwrap(),
            &self.document,
        ));
    }
}

#[tokio::test]
async fn invalid_selection_or_prompt_render_leaves_configuration_journal_and_events_unchanged() {
    let repo = InMemorySessionRepository::new();
    let runtime = runtime_builder(ScriptedProviderPlugin::scripted([]))
        .build()
        .unwrap();
    let session = AgentSession::create_with_spec(
        runtime,
        repo.create_backend_spec("session").unwrap(),
        options(),
    )
    .await
    .unwrap();
    let before = Observation::capture(&session);
    let mut events = session.subscribe().events;

    let error = session
        .set_model(ProviderId::new("missing"), ModelId::new("plain"))
        .unwrap_err();
    assert!(error.to_string().contains("missing"), "{error}");
    before.assert_unchanged(&session);

    let error = session.set_active_tools(["delay", "missing"]).unwrap_err();
    assert!(error.to_string().contains("missing"));
    before.assert_unchanged(&session);

    let error = session.set_active_tools(["delay", "fail"]).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("fixture prompt rendering failed")
    );
    before.assert_unchanged(&session);
    assert!(events.try_recv().is_err());
    assert!(session.is_idle());
    assert!(!session.history().is_materialized());

    session
        .set_active_tools(["delay", "echo", "delay"])
        .unwrap();
    assert_eq!(session.snapshot().agent.active_tools, ["delay", "echo"]);
    assert_eq!(session.snapshot().agent.system_prompt, "delay,echo");
    assert_eq!(
        session.catalog().prompt_options().unwrap().get(),
        r#"{"tools":["delay","echo"]}"#
    );
}

struct FaultyInMemoryBackend {
    header: SessionHeader,
    mutations: Arc<Mutex<Vec<SessionMutation>>>,
    fail_writes: Arc<AtomicBool>,
}

impl SessionJournalBackend for FaultyInMemoryBackend {
    fn append_mutations(&mut self, mutations: &[SessionMutation]) -> Result<(), HistoryError> {
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err(HistoryError::Io(std::io::Error::other(
                "simulated journal write failure",
            )));
        }
        self.mutations
            .lock()
            .unwrap()
            .extend(mutations.iter().cloned());
        Ok(())
    }

    fn load(&mut self) -> Result<LoadedSessionJournal, HistoryError> {
        Ok(LoadedSessionJournal {
            header: self.header.clone(),
            mutations: self.mutations.lock().unwrap().clone(),
            modified_at_ms: Some(self.header.created_at as f64),
        })
    }

    fn storage_key(&self) -> Option<String> {
        Some(format!("memory://faulty/{}", self.header.id))
    }
}

#[tokio::test]
async fn journal_open_failure_rolls_back_every_configuration_setter_and_releases_guards() {
    let header = SessionHeader::new("configuration-write");
    let mutations = Arc::new(Mutex::new(Vec::new()));
    let fail_writes = Arc::new(AtomicBool::new(false));
    let seed_store = SessionStore::with_backend(
        header.clone(),
        Box::new(FaultyInMemoryBackend {
            header: header.clone(),
            mutations: Arc::clone(&mutations),
            fail_writes: Arc::clone(&fail_writes),
        }),
    )
    .unwrap();
    seed_store
        .append_batch([
            SessionEntry::ModelChange(ModelChangeEntry {
                provider: ProviderId::new("scripted"),
                model_id: ModelId::new("reasoning"),
            }),
            SessionEntry::ThinkingLevelChange(ThinkingLevelEntry {
                thinking_level: "high".into(),
            }),
            SessionEntry::ActiveToolsChange(ActiveToolsEntry {
                active_tool_names: vec!["echo".into()],
            }),
        ])
        .unwrap();
    drop(seed_store);

    let runtime = runtime_builder(ScriptedProviderPlugin::scripted([]))
        .build()
        .unwrap();
    let session = AgentSession::open_backend(
        runtime,
        Box::new(FaultyInMemoryBackend {
            header: header.clone(),
            mutations: Arc::clone(&mutations),
            fail_writes: Arc::clone(&fail_writes),
        }),
        options(),
    )
    .await
    .unwrap();
    let before = Observation::capture(&session);
    let mut events = session.subscribe().events;
    let original_bytes = encode_session_jsonl(&header, &mutations.lock().unwrap()).unwrap();
    fail_writes.store(true, Ordering::SeqCst);

    assert!(matches!(
        session.set_model(ProviderId::new("scripted"), ModelId::new("plain")),
        Err(SessionError::Io(_))
    ));
    before.assert_unchanged(&session);
    assert!(matches!(
        session.set_active_tools(["delay"]),
        Err(SessionError::Io(_))
    ));
    before.assert_unchanged(&session);
    assert!(matches!(
        session.set_thinking_level(ThinkingLevel::Low),
        Err(SessionError::Io(_))
    ));
    before.assert_unchanged(&session);
    assert!(events.try_recv().is_err());
    assert!(session.is_idle());
    assert_eq!(
        encode_session_jsonl(&header, &mutations.lock().unwrap()).unwrap(),
        original_bytes
    );

    fail_writes.store(false, Ordering::SeqCst);
    session
        .set_model(ProviderId::new("scripted"), ModelId::new("plain"))
        .unwrap();
    let after = session.snapshot();
    assert_eq!(after.agent.model_id.as_str(), "plain");
    assert_eq!(after.agent.thinking_level, ThinkingLevel::Off);
    assert_eq!(
        session.history().load().unwrap().entries.len(),
        before.document.entries.len() + 2
    );
    let reopened = SessionStore::open_backend(Box::new(FaultyInMemoryBackend {
        header,
        mutations,
        fail_writes,
    }))
    .unwrap();
    assert_eq!(
        reopened.load().unwrap().entries.len(),
        before.document.entries.len() + 2
    );
}

#[tokio::test]
async fn model_and_thinking_commit_in_order_with_immediate_snapshot_reload_and_resume() {
    let repo = InMemorySessionRepository::new();
    saved_log(&repo, "configuration-reload");
    let manager = MultiSessionManager::new(RepositorySessionFactory::new(
        repo.clone(),
        |_request: SessionGenerationRequest| async move {
            let runtime = runtime_builder(ScriptedProviderPlugin::scripted([]))
                .build()
                .unwrap();
            Ok(PreparedSessionGeneration::new(runtime, options()))
        },
    ));
    let managed = manager
        .open_session("configuration-reload", Default::default())
        .await
        .unwrap();
    let session = managed.current();
    let before = Observation::capture(&session);
    let mut events = session.subscribe().events;
    session
        .set_model(ProviderId::new("scripted"), ModelId::new("plain"))
        .unwrap();

    let after = session.snapshot();
    assert_eq!(after.agent.model_id.as_str(), "plain");
    assert_eq!(after.agent.thinking_level, ThinkingLevel::Off);
    let document = session.history().load().unwrap();
    let changes = &document.entries[before.document.entries.len()..];
    assert_eq!(changes.len(), 2);
    assert!(
        matches!(changes[0].entry.as_ref(), SessionEntry::ModelChange(entry) if entry.model_id.as_str() == "plain")
    );
    assert!(
        matches!(changes[1].entry.as_ref(), SessionEntry::ThinkingLevelChange(entry) if entry.thinking_level == "off")
    );
    assert!(
        matches!(events.try_recv().unwrap().event, AgentSessionEvent::EntryAppended { entry, .. } if entry.id == changes[0].id)
    );
    assert!(
        matches!(events.try_recv().unwrap().event, AgentSessionEvent::EntryAppended { entry, .. } if entry.id == changes[1].id)
    );
    assert!(matches!(
        events.try_recv().unwrap().event,
        AgentSessionEvent::ThinkingLevelChanged {
            level: ThinkingLevel::Off
        }
    ));
    assert!(events.try_recv().is_err());

    let unchanged = Observation::capture(&session);
    session.set_thinking_level(ThinkingLevel::High).unwrap();
    unchanged.assert_unchanged(&session);
    assert!(events.try_recv().is_err());
    session
        .set_model(ProviderId::new("scripted"), ModelId::new("reasoning"))
        .unwrap();
    assert_eq!(
        session.history().load().unwrap().entries.len(),
        document.entries.len() + 1
    );
    assert!(
        matches!(events.try_recv().unwrap().event, AgentSessionEvent::EntryAppended { entry, .. } if matches!(entry.entry.as_ref(), SessionEntry::ModelChange(_)))
    );
    assert!(events.try_recv().is_err());
    session.set_thinking_level(ThinkingLevel::Low).unwrap();
    session
        .set_active_tools(["delay", "echo", "delay"])
        .unwrap();
    let expected = session.snapshot().agent;

    managed.reload().await.unwrap();
    let reloaded = managed.current();
    assert!(session.is_closed());
    assert_eq!(reloaded.snapshot().agent.model_id, expected.model_id);
    assert_eq!(
        reloaded.snapshot().agent.thinking_level,
        expected.thinking_level
    );
    assert_eq!(
        reloaded.snapshot().agent.active_tools,
        expected.active_tools
    );
    assert_eq!(
        reloaded.snapshot().agent.system_prompt,
        expected.system_prompt
    );
    manager.shutdown().await.unwrap();

    let runtime = runtime_builder(ScriptedProviderPlugin::scripted([]))
        .build()
        .unwrap();
    let resumed = AgentSession::open_store(
        runtime,
        repo.open("configuration-reload").unwrap(),
        options(),
    )
    .await
    .unwrap();
    assert_eq!(resumed.snapshot().agent.model_id, expected.model_id);
    assert_eq!(
        resumed.snapshot().agent.thinking_level,
        expected.thinking_level
    );
    assert_eq!(resumed.snapshot().agent.active_tools, expected.active_tools);
    assert_eq!(
        resumed.snapshot().agent.system_prompt,
        expected.system_prompt
    );
}

#[tokio::test]
async fn streaming_accepts_model_selection_and_closed_sessions_reject_configuration() {
    let provider = ScriptedProviderPlugin::scripted([ScriptedTurn::WaitForAbort]);
    let requests = provider.provider();
    let runtime = runtime_builder(provider).build().unwrap();
    let session = AgentSession::create_ephemeral(runtime, options())
        .await
        .unwrap();
    let running = session.clone();
    let run = tokio::spawn(async move { running.prompt("wait for cancellation").await });
    tokio::time::timeout(Duration::from_secs(2), async {
        while requests.requests().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let before = Observation::capture(&session);
    let mut events = session.subscribe().events;
    assert!(matches!(
        session.set_active_tools(["delay"]),
        Err(SessionError::Busy)
    ));
    before.assert_unchanged(&session);
    assert!(events.try_recv().is_err());

    session.set_thinking_level(ThinkingLevel::Low).unwrap();
    assert_eq!(session.snapshot().agent.thinking_level, ThinkingLevel::Low);
    session
        .set_model(ProviderId::new("scripted"), ModelId::new("plain"))
        .unwrap();
    let after = session.snapshot();
    assert_eq!(after.agent.model_id.as_str(), "plain");
    assert_eq!(after.agent.thinking_level, ThinkingLevel::Off);
    assert_eq!(after.agent.active_tools, before.snapshot.agent.active_tools);
    assert!(after.agent.is_running);
    assert!(Arc::ptr_eq(
        &after.agent.messages,
        &before.snapshot.agent.messages
    ));
    assert_eq!(
        session.history().load().unwrap().entries.len(),
        before.document.entries.len() + 3
    );
    session
        .set_session_name(Some("streaming session".into()))
        .unwrap();
    assert_eq!(
        session.snapshot().name.as_deref(),
        Some("streaming session")
    );
    let leaf = session.history().leaf_id().unwrap();
    session
        .set_label(&leaf, Some("live bookmark".into()))
        .unwrap();
    assert_eq!(
        session
            .history()
            .load()
            .unwrap()
            .labels
            .get(&leaf)
            .map(String::as_str),
        Some("live bookmark")
    );

    session.abort();
    tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    session.shutdown().await;
    let before = Observation::capture(&session);
    let mut events = session.subscribe().events;
    assert!(matches!(
        session.set_model(ProviderId::new("scripted"), ModelId::new("plain")),
        Err(SessionError::Closed)
    ));
    assert!(matches!(
        session.set_thinking_level(ThinkingLevel::Low),
        Err(SessionError::Closed)
    ));
    assert!(matches!(
        session.set_active_tools(["delay"]),
        Err(SessionError::Closed)
    ));
    before.assert_unchanged(&session);
    assert!(events.try_recv().is_err());
}
