use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_agent::AgentOptions;
use pi_core::{ContentBlock, ModelId, ModelSpec, PluginId, ProviderId, ToolCallId, ToolResult};
use pi_plugin::{PluginContext, PresentationMode, ProviderPlugin, ProviderRegisterContext};
use pi_plugin_find::FindPlugin;
use pi_plugin_grep::GrepPlugin;
use pi_plugin_ls::LsPlugin;
use pi_plugin_read::ReadPlugin;
use pi_plugin_subagents::{SubagentLoaderOptions, SubagentRuntime, SubagentsPlugin};
use pi_runtime::PiRuntime;
use pi_session::{
    AgentSessionOptions, MultiSessionManager, PiPluginContext, PluginContextBinding,
    PreparedSessionGeneration, SessionError, SessionGenerationFactory, SessionGenerationRequest,
};
use pi_test_support::{ScriptedProvider, ScriptedProviderPlugin, ScriptedTurn, raw_json_value};
use serde_json::{Value, json};

type RecordedRuntimes = Arc<Mutex<std::collections::HashMap<String, PiRuntime>>>;

#[derive(Clone)]
struct TestSession {
    session: pi_session::PiSession,
    runtimes: RecordedRuntimes,
}

impl std::ops::Deref for TestSession {
    type Target = pi_session::PiSession;
    fn deref(&self) -> &Self::Target {
        &self.session
    }
}

type RecordedProviders = Arc<Mutex<Vec<(usize, Arc<ScriptedProvider>)>>>;

struct TestModelCatalogPlugin;

#[pi_plugin::provider_plugin]
impl ProviderPlugin for TestModelCatalogPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("test-model-catalog")
    }

    fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
        let mut model = ModelSpec::new("scripted", "test", "Test", "scripted");
        model.reasoning = true;
        context.register_model(model)
    }
}

#[derive(Clone)]
struct TestFactory {
    subagents: SubagentRuntime,
    binding: PluginContextBinding,
    providers: RecordedProviders,
    runtimes: RecordedRuntimes,
    root_turns: Vec<ScriptedTurn>,
    child_turns: Vec<ScriptedTurn>,
    agent_paths: Vec<PathBuf>,
}

impl TestFactory {
    fn new(child_turns: impl IntoIterator<Item = ScriptedTurn>) -> Self {
        Self {
            subagents: SubagentRuntime::default(),
            binding: PluginContextBinding::new(),
            providers: Arc::new(Mutex::new(Vec::new())),
            runtimes: Arc::default(),
            root_turns: Vec::new(),
            child_turns: child_turns.into_iter().collect(),
            agent_paths: Vec::new(),
        }
    }

    fn with_root_turns(mut self, turns: impl IntoIterator<Item = ScriptedTurn>) -> Self {
        self.root_turns = turns.into_iter().collect();
        self
    }
}

#[async_trait]
impl SessionGenerationFactory for TestFactory {
    fn session_registered(&self, session: &pi_session::PiSession) {
        self.binding.bind(session.clone());
    }

    async fn prepare_generation(
        &self,
        request: SessionGenerationRequest,
    ) -> Result<PreparedSessionGeneration, SessionError> {
        let initial_state = request.initial_state;
        let cwd = request.cwd;
        let depth = request
            .session_path
            .components()
            .filter(|component| component.as_os_str() == "isolated")
            .count();
        let turns = if depth == 0 {
            self.root_turns.clone()
        } else {
            self.child_turns.clone()
        };
        let provider_plugin = ScriptedProviderPlugin::scripted(turns);
        self.providers
            .lock()
            .unwrap()
            .push((depth, provider_plugin.provider()));
        let plugin_context = Arc::new(PiPluginContext::new(
            PresentationMode::Print,
            false,
            self.binding.clone(),
        ));
        let context_access: Arc<dyn PluginContext> = plugin_context.clone();
        let mut loader_options = SubagentLoaderOptions::new(&cwd, &cwd);
        loader_options.additional_paths = self.agent_paths.clone();
        let subagents = SubagentsPlugin::load(self.subagents.clone(), loader_options)
            .map_err(|error| SessionError::Runtime(error.to_string()))?;
        let (provider_id, model_id, thinking_level, active_tools) =
            initial_state.as_ref().map_or_else(
                || {
                    (
                        ProviderId::new("scripted"),
                        ModelId::new("test"),
                        pi_core::ThinkingLevel::Off,
                        [
                            "read",
                            "grep",
                            "find",
                            "ls",
                            "spawn_agent",
                            "send_message",
                            "followup_task",
                            "wait_agent",
                            "interrupt_agent",
                            "list_agents",
                        ]
                        .map(str::to_string)
                        .to_vec(),
                    )
                },
                |state| {
                    (
                        state.model.provider.clone(),
                        state.model.model_id.clone(),
                        state.thinking_level,
                        state.active_tools.clone(),
                    )
                },
            );
        let runtime = request
            .generation_overlay
            .apply_to(PiRuntime::builder())
            .plugin_context(context_access)
            .provider_plugin(provider_plugin)
            .provider_plugin(TestModelCatalogPlugin)
            .plugin(subagents)
            .plugin(ReadPlugin)
            .plugin(GrepPlugin)
            .plugin(FindPlugin)
            .plugin(LsPlugin)
            .agent_options(AgentOptions {
                provider_id,
                model_id,
                thinking_level,
                active_tools,
                cwd,
                ..AgentOptions::default()
            })
            .build()?;
        let options = AgentSessionOptions::default();
        let captured = runtime.clone();
        let runtimes = Arc::clone(&self.runtimes);
        Ok(
            PreparedSessionGeneration::new(runtime, options).bind_session(move |session| {
                runtimes
                    .lock()
                    .unwrap()
                    .insert(session.history().id().to_owned(), captured);
                plugin_context.bind_generation_session(session);
            }),
        )
    }
}

async fn invoke(root: &TestSession, name: &str, input: Value) -> pi_core::ToolResult {
    let session = root.current();
    // The fixture retains its composed runtime; production Session exposes no mutable owner.
    let runtime = root
        .runtimes
        .lock()
        .unwrap()
        .get(&root.id())
        .unwrap()
        .clone();
    let tool = runtime
        .agent()
        .runtime()
        .registries()
        .tool(name)
        .unwrap_or_else(|| panic!("missing tool {name}"));
    let (_, signal) = pi_core::AbortHandle::new();
    let context = pi_plugin::ToolContext::with_plugin_context(
        root.cwd(),
        signal,
        pi_plugin::ContextParts::new(session.plugin_context(pi_plugin::PluginContextScope::Base)),
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tool.execute(
            context,
            ToolCallId::new(format!("test-{name}")),
            raw_json_value(&input),
            pi_plugin::ToolUpdateSink::channel().0,
        ),
    )
    .await
    .unwrap_or_else(|_| panic!("tool {name} must settle"))
    .unwrap_or_else(|error| panic!("tool {name} failed: {error}"))
}

fn tool_text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_details(result: &ToolResult) -> Value {
    serde_json::from_str(result.details.as_ref().unwrap().get()).unwrap()
}

async fn root(
    factory: TestFactory,
    directory: &tempfile::TempDir,
) -> (MultiSessionManager, TestSession) {
    let runtimes = Arc::clone(&factory.runtimes);
    let manager = MultiSessionManager::new(factory);
    let root = manager
        .create_session(pi_session::CreateSessionOptions::new(
            directory.path(),
            directory.path().join("parent.jsonl"),
        ))
        .await
        .unwrap();
    (
        manager,
        TestSession {
            session: root,
            runtimes,
        },
    )
}

fn assert_no_desktop_widgets(root: &pi_session::PiSession) {
    let document = root.current().history().load().unwrap();
    assert!(
        document
            .entries
            .iter()
            .all(|entry| { serde_json::to_value(entry).unwrap()["customType"] != "pi.ui.widget" })
    );
}

fn joined_reports(root: &pi_session::PiSession) -> Vec<Value> {
    root.current()
        .history()
        .load()
        .unwrap()
        .entries
        .iter()
        .filter_map(|entry| {
            let value = serde_json::to_value(entry).unwrap();
            if value["type"] == "custom_message" && value["customType"] == "agent_settled" {
                Some(value)
            } else if value["type"] == "message"
                && value["message"]["role"] == "custom"
                && value["message"]["customType"] == "agent_settled"
            {
                Some(value["message"].clone())
            } else {
                None
            }
        })
        .collect()
}

async fn wait_for_agent_state(root: &TestSession, agent_id: &str, expected: &str) -> Value {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let snapshot = invoke(root, "list_agents", json!({})).await;
        if let Some(agent) = tool_details(&snapshot)["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|agent| agent["id"] == agent_id)
            && agent["state"] == expected
        {
            return agent.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "agent {agent_id} did not reach {expected}: {:?}",
            snapshot.details
        );
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn native_commands_preserve_agent_control_without_desktop_state() {
    let directory = tempfile::tempdir().unwrap();
    let (manager, root) = root(
        TestFactory::new([
            ScriptedTurn::WaitForAbort,
            ScriptedTurn::Text("follow-up result".into()),
        ]),
        &directory,
    )
    .await;
    let spawn = invoke(
        &root,
        "spawn_agent",
        json!({"agent":"reviewer","task":"review task"}),
    )
    .await;
    let id = tool_details(&spawn)["agentId"]
        .as_str()
        .unwrap()
        .to_string();
    let started = wait_for_agent_state(&root, &id, "running").await;
    assert_eq!(started["childSessionId"], tool_details(&spawn)["sessionId"]);

    let stopped = root
        .current()
        .prompt(pi_session::SessionInput::new(format!(
            "/subagents:interrupt {}",
            json!({"target":id}),
        )))
        .await
        .unwrap();
    assert!(matches!(stopped, pi_session::PromptOutcome::Handled));
    invoke(
        &root,
        "wait_agent",
        json!({"targets":[id],"timeoutMs":2000}),
    )
    .await;
    wait_for_agent_state(&root, &id, "interrupted").await;

    let followed_up = root
        .current()
        .prompt(pi_session::SessionInput::new(format!(
            "/subagents:followup {}",
            json!({"target":id,"task":"continue"}),
        )))
        .await
        .unwrap();
    assert!(matches!(followed_up, pi_session::PromptOutcome::Handled));
    invoke(
        &root,
        "wait_agent",
        json!({"targets":[id],"timeoutMs":2000}),
    )
    .await;
    let completed = wait_for_agent_state(&root, &id, "idle").await;
    assert_eq!(completed["childSessionId"], started["childSessionId"]);
    assert_no_desktop_widgets(&root);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_commands_reject_foreign_agents_and_reload_restores_ownership() {
    let directory = tempfile::tempdir().unwrap();
    let (manager, root) = root(
        TestFactory::new([ScriptedTurn::WaitForAbort, ScriptedTurn::WaitForAbort]),
        &directory,
    )
    .await;
    let spawn = invoke(
        &root,
        "spawn_agent",
        json!({"agent":"reviewer","task":"wait"}),
    )
    .await;
    let id = tool_details(&spawn)["agentId"]
        .as_str()
        .unwrap()
        .to_string();
    let other = manager
        .create_session(pi_session::CreateSessionOptions::new(
            directory.path(),
            directory.path().join("other.jsonl"),
        ))
        .await
        .unwrap();
    let error = other
        .current()
        .prompt(pi_session::SessionInput::new(format!(
            "/subagents:interrupt {}",
            json!({"target":id}),
        )))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not a direct child"));
    root.reload().await.unwrap();
    let restored = wait_for_agent_state(&root, &id, "interrupted").await;
    assert_eq!(restored["id"], id);
    root.current()
        .prompt(pi_session::SessionInput::new(format!(
            "/subagents:followup {}",
            json!({"target":id,"task":"continue"}),
        )))
        .await
        .unwrap();
    invoke(&root, "interrupt_agent", json!({"target":id})).await;
    wait_for_agent_state(&root, &id, "interrupted").await;
    assert_no_desktop_widgets(&root);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn spawn_wait_message_and_followup_reuse_one_agent_session() {
    let directory = tempfile::tempdir().unwrap();
    let factory = TestFactory::new([
        ScriptedTurn::Text("first review".into()),
        ScriptedTurn::Text("second review".into()),
    ]);
    let providers = factory.providers.clone();
    let (manager, root) = root(factory, &directory).await;

    let spawn = invoke(
        &root,
        "spawn_agent",
        json!({"agent":"reviewer","task":"review once"}),
    )
    .await;
    let details = tool_details(&spawn);
    let agent_id = details["agentId"].as_str().unwrap().to_string();
    let isolated_session_id = details["isolatedSessionId"].as_str().unwrap().to_string();
    let spawned_session_id = details["sessionId"].as_str().unwrap().to_string();
    assert!(!agent_id.is_empty());
    assert!(!isolated_session_id.is_empty());
    let spawn_text = tool_text(&spawn);
    assert!(spawn_text.contains(&format!("Agent ID: {agent_id}")));
    assert!(spawn_text.contains(&format!("Child session ID: {spawned_session_id}")));

    let first = invoke(
        &root,
        "wait_agent",
        json!({"targets":[agent_id],"mode":"all","timeoutMs":2000}),
    )
    .await;
    assert_eq!(tool_details(&first)["agents"][0]["state"], "idle");
    assert_eq!(
        tool_details(&first)["agents"][0]["lastReport"]["summary"],
        "first review"
    );
    assert_eq!(
        tool_details(&first)["agents"][0]["lastReport"]["outcome"],
        "succeeded"
    );
    let first_text = tool_text(&first);
    assert!(first_text.contains(&format!("Agent ID: {agent_id}")));
    assert!(first_text.contains(&format!("Child session ID: {spawned_session_id}")));
    assert!(first_text.contains("State: idle"));
    assert!(first_text.contains("Outcome: succeeded"));
    assert!(first_text.contains("Summary: first review"));
    let child_session_id = tool_details(&first)["agents"][0]["childSessionId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(spawned_session_id, child_session_id);

    let sent = invoke(
        &root,
        "send_message",
        json!({"target":agent_id,"message":"preserve this context"}),
    )
    .await;
    assert_eq!(tool_details(&sent)["acceptedAs"], "mailbox");
    let sent_text = tool_text(&sent);
    assert!(sent_text.contains(&format!("Target: {agent_id}")));
    assert!(sent_text.contains("Delivery: mailbox"));
    let follow = invoke(
        &root,
        "followup_task",
        json!({"target":agent_id,"task":"review again"}),
    )
    .await;
    assert_eq!(tool_details(&follow)["started"], true);
    let follow_text = tool_text(&follow);
    assert!(follow_text.contains(&format!("Agent ID: {agent_id}")));
    assert!(follow_text.contains("Follow-up started a new turn"));
    let second = invoke(
        &root,
        "wait_agent",
        json!({"targets":[agent_id],"mode":"all","timeoutMs":2000}),
    )
    .await;
    assert_eq!(
        tool_details(&second)["agents"][0]["lastReport"]["summary"],
        "second review"
    );
    assert_eq!(
        tool_details(&second)["agents"][0]["childSessionId"],
        child_session_id
    );
    let child_provider = providers
        .lock()
        .unwrap()
        .iter()
        .find(|(depth, _)| *depth == 1)
        .unwrap()
        .1
        .clone();
    assert_eq!(child_provider.requests().len(), 2);
    assert!(
        format!("{:?}", child_provider.requests()[1].messages).contains("preserve this context")
    );

    let list = invoke(&root, "list_agents", json!({})).await;
    assert_eq!(tool_details(&list)["agents"].as_array().unwrap().len(), 1);
    let list_text = tool_text(&list);
    assert!(list_text.contains(&format!("Agent ID: {agent_id}")));
    assert!(list_text.contains(&format!("Child session ID: {child_session_id}")));
    assert!(list_text.contains("State: idle"));
    assert!(list_text.contains("Summary: second review"));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn child_message_sent_before_parent_wait_is_not_lost() {
    let directory = tempfile::tempdir().unwrap();
    let factory = TestFactory::new([ScriptedTurn::WaitForAbort])
        .with_root_turns([ScriptedTurn::WaitForAbort]);
    let providers = Arc::clone(&factory.providers);
    let (manager, root) = root(factory, &directory).await;

    let running_root = root.current();
    let root_turn = tokio::spawn(async move { running_root.prompt("hold parent open").await });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while !root.current().snapshot().agent.is_running
        || !providers
            .lock()
            .unwrap()
            .iter()
            .any(|(depth, provider)| *depth == 0 && !provider.requests().is_empty())
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "parent turn did not start"
        );
        tokio::task::yield_now().await;
    }

    let spawn = invoke(
        &root,
        "spawn_agent",
        json!({"agent":"reviewer","task":"hold child open","detached":true}),
    )
    .await;
    let agent_id = tool_details(&spawn)["agentId"]
        .as_str()
        .unwrap()
        .to_string();
    let child_session_id = tool_details(&spawn)["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let child = manager
        .sessions()
        .into_iter()
        .find(|session| session.id() == child_session_id)
        .expect("spawned child session");

    let sent = invoke(
        &TestSession {
            session: child.clone(),
            runtimes: Arc::clone(&root.runtimes),
        },
        "send_message",
        json!({"target":"parent","message":"CHILD_READY"}),
    )
    .await;
    let event_id = tool_details(&sent)["eventRecordId"]
        .as_str()
        .unwrap()
        .to_string();
    let event_seq = tool_details(&sent)["eventRecordSeq"].as_u64().unwrap();

    // This deliberately begins after send_message has returned. The old
    // process-local waiter split routed the message away from wait_agent and
    // timed out here.
    let waited = invoke(
        &root,
        "wait_agent",
        json!({"targets":[agent_id],"mode":"any","timeoutMs":200}),
    )
    .await;
    let details = tool_details(&waited);
    assert!(format!("{:?}", waited.content).contains("CHILD_READY"));
    assert_eq!(details["state"], "ready");
    assert_eq!(details["messages"][0]["id"], event_id);
    assert_eq!(details["messages"][0]["sequence"], event_seq);
    assert_eq!(details["messages"][0]["from"], agent_id);
    assert_eq!(details["messages"][0]["message"], "CHILD_READY");
    let repeated = invoke(
        &root,
        "wait_agent",
        json!({"targets":[agent_id],"mode":"any","timeoutMs":0}),
    )
    .await;
    assert_eq!(tool_details(&repeated)["timedOut"], true);

    let record = root
        .current()
        .history()
        .load()
        .unwrap()
        .entries
        .into_iter()
        .find(|record| record.id == event_id)
        .expect("durable collaboration event");
    let record = serde_json::to_value(record).unwrap();
    assert_eq!(record["seq"], event_seq);
    assert_eq!(record["customType"], "pi.subagents.event");
    assert_eq!(record["data"]["kind"], "message");
    assert_eq!(record["data"]["recipientSessionId"], root.id());

    invoke(&root, "interrupt_agent", json!({"target":agent_id})).await;
    root.current().abort();
    root_turn.await.unwrap().unwrap();
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn child_message_to_an_idle_parent_is_durable_before_projection() {
    let directory = tempfile::tempdir().unwrap();
    let factory = TestFactory::new([ScriptedTurn::WaitForAbort])
        .with_root_turns([ScriptedTurn::WaitForAbort]);
    let (manager, root) = root(factory, &directory).await;
    let spawn = invoke(
        &root,
        "spawn_agent",
        json!({"agent":"reviewer","task":"hold child open","detached":true}),
    )
    .await;
    let agent_id = tool_details(&spawn)["agentId"]
        .as_str()
        .unwrap()
        .to_string();
    let child_session_id = tool_details(&spawn)["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let child = manager
        .sessions()
        .into_iter()
        .find(|session| session.id() == child_session_id)
        .expect("spawned child session");

    assert!(!root.current().snapshot().agent.is_running);
    let sent = invoke(
        &TestSession {
            session: child.clone(),
            runtimes: Arc::clone(&root.runtimes),
        },
        "send_message",
        json!({"target":"parent","message":"WAKE_IDLE_PARENT"}),
    )
    .await;
    let event_id = tool_details(&sent)["eventRecordId"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        root.current()
            .history()
            .load()
            .unwrap()
            .entries
            .iter()
            .any(|record| record.id == event_id)
    );

    invoke(&root, "interrupt_agent", json!({"target":agent_id})).await;
    root.current().abort();
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn parent_message_sent_before_child_wait_is_not_lost() {
    let directory = tempfile::tempdir().unwrap();
    let (manager, root) = root(TestFactory::new([ScriptedTurn::WaitForAbort]), &directory).await;
    let spawn = invoke(
        &root,
        "spawn_agent",
        json!({"agent":"reviewer","task":"hold child open","detached":true}),
    )
    .await;
    let agent_id = tool_details(&spawn)["agentId"]
        .as_str()
        .unwrap()
        .to_string();
    let child_session_id = tool_details(&spawn)["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let child = manager
        .sessions()
        .into_iter()
        .find(|session| session.id() == child_session_id)
        .expect("spawned child session");

    let sent = invoke(
        &root,
        "send_message",
        json!({"target":agent_id,"message":"PARENT_READY"}),
    )
    .await;
    let event_id = tool_details(&sent)["eventRecordId"]
        .as_str()
        .unwrap()
        .to_string();

    let waited = invoke(
        &TestSession {
            session: child.clone(),
            runtimes: Arc::clone(&root.runtimes),
        },
        "wait_agent",
        json!({"targets":["parent"],"mode":"any","timeoutMs":200}),
    )
    .await;
    let details = tool_details(&waited);
    assert!(format!("{:?}", waited.content).contains("PARENT_READY"));
    assert_eq!(details["state"], "ready");
    assert_eq!(details["messages"][0]["id"], event_id);
    assert_eq!(details["messages"][0]["from"], "parent");
    assert_eq!(details["messages"][0]["message"], "PARENT_READY");

    invoke(&root, "interrupt_agent", json!({"target":agent_id})).await;
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn interrupt_stops_only_the_active_turn_and_agent_remains_reusable() {
    let directory = tempfile::tempdir().unwrap();
    let factory = TestFactory::new([
        ScriptedTurn::WaitForAbort,
        ScriptedTurn::WaitForAbort,
        ScriptedTurn::Text("recovered follow-up".into()),
    ]);
    let (manager, root) = root(factory, &directory).await;
    let spawn = invoke(
        &root,
        "spawn_agent",
        json!({"agent":"reviewer","task":"wait"}),
    )
    .await;
    let agent_id = tool_details(&spawn)["agentId"]
        .as_str()
        .unwrap()
        .to_string();

    let sent = invoke(
        &root,
        "send_message",
        json!({"target":agent_id,"message":"steer while active"}),
    )
    .await;
    assert_eq!(tool_details(&sent)["acceptedAs"], "steer");
    let cancellation = invoke(&root, "interrupt_agent", json!({"target":agent_id})).await;
    assert!(tool_text(&cancellation).contains(&format!("Agent ID: {agent_id}")));
    let interrupted = invoke(
        &root,
        "wait_agent",
        json!({"targets":[agent_id],"timeoutMs":2000}),
    )
    .await;
    assert_eq!(
        tool_details(&interrupted)["agents"][0]["state"],
        "interrupted"
    );
    assert!(tool_text(&interrupted).contains("State: interrupted"));

    let follow = invoke(
        &root,
        "followup_task",
        json!({"target":agent_id,"task":"continue"}),
    )
    .await;
    assert_eq!(tool_details(&follow)["started"], true);
    let followup_message = invoke(
        &root,
        "send_message",
        json!({"target":agent_id,"message":"steer the follow-up"}),
    )
    .await;
    assert_eq!(tool_details(&followup_message)["acceptedAs"], "steer");
    invoke(&root, "interrupt_agent", json!({"target":agent_id})).await;
    let second_interrupted = invoke(
        &root,
        "wait_agent",
        json!({"targets":[agent_id],"timeoutMs":2000}),
    )
    .await;
    assert_eq!(
        tool_details(&second_interrupted)["agents"][0]["state"],
        "interrupted"
    );
    let final_follow = invoke(
        &root,
        "followup_task",
        json!({"target":agent_id,"task":"finish"}),
    )
    .await;
    assert_eq!(tool_details(&final_follow)["started"], true);
    let recovered = invoke(
        &root,
        "wait_agent",
        json!({"targets":[agent_id],"timeoutMs":2000}),
    )
    .await;
    assert_eq!(tool_details(&recovered)["agents"][0]["state"], "idle");
    assert_eq!(
        tool_details(&recovered)["agents"][0]["lastReport"]["summary"],
        "recovered follow-up"
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn wait_any_is_a_race_and_wait_all_is_a_barrier() {
    let directory = tempfile::tempdir().unwrap();
    let (manager, root) = root(TestFactory::new([ScriptedTurn::WaitForAbort]), &directory).await;
    let (left, right) = tokio::join!(
        invoke(
            &root,
            "spawn_agent",
            json!({"agent":"reviewer","task":"left"}),
        ),
        invoke(
            &root,
            "spawn_agent",
            json!({"agent":"reviewer","task":"right"}),
        )
    );
    let left_id = tool_details(&left)["agentId"].as_str().unwrap().to_string();
    let right_id = tool_details(&right)["agentId"]
        .as_str()
        .unwrap()
        .to_string();

    invoke(&root, "interrupt_agent", json!({"target":left_id})).await;
    let raced = invoke(
        &root,
        "wait_agent",
        json!({"targets":[left_id,right_id],"mode":"any","timeoutMs":2000}),
    )
    .await;
    assert_eq!(tool_details(&raced)["state"], "ready");
    let states = tool_details(&raced)["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| agent["state"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert!(states.iter().any(|state| state == "interrupted"));
    assert!(states.iter().any(|state| state == "running"));

    invoke(&root, "interrupt_agent", json!({"target":right_id})).await;
    let barrier = invoke(
        &root,
        "wait_agent",
        json!({"targets":[left_id,right_id],"mode":"all","timeoutMs":2000}),
    )
    .await;
    assert_eq!(tool_details(&barrier)["state"], "ready");
    assert!(
        tool_details(&barrier)["agents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|agent| agent["state"] == "interrupted")
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn completed_reports_are_bounded_before_entering_the_parent_context() {
    let directory = tempfile::tempdir().unwrap();
    let result = "result-".repeat(4_000);
    let (manager, root) = root(
        TestFactory::new([ScriptedTurn::Text(result.clone())]),
        &directory,
    )
    .await;
    let spawn = invoke(
        &root,
        "spawn_agent",
        json!({"agent":"reviewer","task":"return a large report"}),
    )
    .await;
    let agent_id = tool_details(&spawn)["agentId"]
        .as_str()
        .unwrap()
        .to_string();

    let completed = invoke(
        &root,
        "wait_agent",
        json!({"targets":[agent_id],"mode":"all","timeoutMs":2000}),
    )
    .await;
    let report = &tool_details(&completed)["agents"][0]["lastReport"];
    let summary = report["summary"].as_str().unwrap();
    assert_eq!(report["truncated"], true);
    assert!(summary.ends_with('…'));
    assert!(summary.len() < result.len());
    assert!(summary.len() <= 16 * 1024);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn profile_without_model_or_thinking_inherits_the_parent_selection() {
    let directory = tempfile::tempdir().unwrap();
    let agent_root = directory.path().join("agents");
    std::fs::create_dir_all(&agent_root).unwrap();
    std::fs::write(
        agent_root.join("inherited.md"),
        "---\nname: inherited\ndescription: Profile with no runtime selection\ntools: read\n---\nComplete the task.",
    )
    .unwrap();
    let mut factory = TestFactory::new([ScriptedTurn::Text("done".into())]);
    factory.agent_paths.push(agent_root);
    let (manager, root) = root(factory, &directory).await;
    let spawn = invoke(
        &root,
        "spawn_agent",
        json!({
            "agent":"inherited",
            "task":"inherit the current runtime selection",
            "detached":true
        }),
    )
    .await;
    let child_session_id = tool_details(&spawn)["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let child = manager
        .sessions()
        .into_iter()
        .find(|session| session.id() == child_session_id)
        .expect("spawned child session");
    let child_session = child.current();
    let agent = child_session.snapshot().agent;
    assert_eq!(
        (agent.provider_id, agent.model_id),
        (ProviderId::new("scripted"), ModelId::new("test"))
    );
    assert_eq!(agent.thinking_level, pi_core::ThinkingLevel::Off);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn spawn_fork_turns_keeps_only_the_requested_recent_parent_turns() {
    let directory = tempfile::tempdir().unwrap();
    let factory = TestFactory::new([ScriptedTurn::Text("child result".into())]).with_root_turns([
        ScriptedTurn::Text("answer one".into()),
        ScriptedTurn::Text("answer two".into()),
        ScriptedTurn::Text("answer three".into()),
    ]);
    let providers = Arc::clone(&factory.providers);
    let (manager, root) = root(factory, &directory).await;
    root.current().prompt("user one").await.unwrap();
    root.current().prompt("user two").await.unwrap();
    root.current().prompt("user three").await.unwrap();

    let spawn = invoke(
        &root,
        "spawn_agent",
        json!({
            "agent":"reviewer",
            "task":"use recent context",
            "fork_turns":"2",
            "detached":true
        }),
    )
    .await;
    let id = tool_details(&spawn)["agentId"]
        .as_str()
        .unwrap()
        .to_string();
    wait_for_agent_state(&root, &id, "idle").await;

    let child_request = providers
        .lock()
        .unwrap()
        .iter()
        .filter(|(depth, _)| *depth == 1)
        .find_map(|(_, provider)| provider.requests().into_iter().next())
        .expect("child provider request");
    let messages = serde_json::to_string(&child_request.messages).unwrap();
    assert!(!messages.contains("user one"));
    assert!(!messages.contains("answer one"));
    assert!(messages.contains("user two"));
    assert!(messages.contains("answer two"));
    assert!(messages.contains("user three"));
    assert!(messages.contains("answer three"));
    assert!(messages.contains("use recent context"));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn completed_reports_join_the_parent_context_unless_detached() {
    let directory = tempfile::tempdir().unwrap();
    let (manager, root) = root(
        TestFactory::new([
            ScriptedTurn::Text("joined result".into()),
            ScriptedTurn::Text("detached result".into()),
        ]),
        &directory,
    )
    .await;
    let joined = invoke(
        &root,
        "spawn_agent",
        json!({"agent":"reviewer","task":"join this result"}),
    )
    .await;
    let joined_id = tool_details(&joined)["agentId"]
        .as_str()
        .unwrap()
        .to_string();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let reports = joined_reports(&root);
        if let Some(report) = reports.first() {
            assert_eq!(report["details"]["agentId"], joined_id);
            assert_eq!(report["details"]["report"]["summary"], "joined result");
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "completed report did not join the parent context: agents={:?}, entries={:?}",
            invoke(&root, "list_agents", json!({})).await.details,
            root.current().history().load().unwrap().entries
        );
        tokio::task::yield_now().await;
    }

    let detached = invoke(
        &root,
        "spawn_agent",
        json!({"agent":"reviewer","task":"do not join this result","detached":true}),
    )
    .await;
    let detached_id = tool_details(&detached)["agentId"]
        .as_str()
        .unwrap()
        .to_string();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let snapshot = invoke(&root, "list_agents", json!({})).await;
        let snapshot_details = tool_details(&snapshot);
        let detached = snapshot_details["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|agent| agent["id"] == detached_id)
            .unwrap();
        if detached["state"] == "idle" {
            assert_eq!(detached["detached"], true);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "detached agent did not settle"
        );
        tokio::task::yield_now().await;
    }
    tokio::task::yield_now().await;
    assert_eq!(joined_reports(&root).len(), 1);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn launches_over_the_root_concurrency_limit_queue_and_start_fifo() {
    let directory = tempfile::tempdir().unwrap();
    let (manager, root) = root(TestFactory::new([ScriptedTurn::WaitForAbort]), &directory).await;
    let mut ids = Vec::new();
    for index in 0..10 {
        let spawn = invoke(
            &root,
            "spawn_agent",
            json!({"agent":"reviewer","task":format!("task {index}")}),
        )
        .await;
        ids.push(
            tool_details(&spawn)["agentId"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    let snapshot = invoke(&root, "list_agents", json!({})).await;
    assert_eq!(tool_details(&snapshot)["agents"][8]["state"], "queued");
    assert_eq!(tool_details(&snapshot)["agents"][9]["state"], "queued");

    invoke(&root, "interrupt_agent", json!({"target":ids[0]})).await;
    invoke(
        &root,
        "wait_agent",
        json!({"targets":[ids[0]],"mode":"all","timeoutMs":2000}),
    )
    .await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let snapshot = invoke(&root, "list_agents", json!({})).await;
        if tool_details(&snapshot)["agents"][8]["state"] == "running"
            && tool_details(&snapshot)["agents"][9]["state"] == "queued"
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "queued agent did not start"
        );
        tokio::task::yield_now().await;
    }

    invoke(&root, "interrupt_agent", json!({"target":ids[1]})).await;
    invoke(
        &root,
        "wait_agent",
        json!({"targets":[ids[1]],"mode":"all","timeoutMs":2000}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let snapshot = invoke(&root, "list_agents", json!({})).await;
        if tool_details(&snapshot)["agents"][9]["state"] == "running" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "second queued agent did not start in FIFO order"
        );
        tokio::task::yield_now().await;
    }

    for id in &ids[2..] {
        invoke(&root, "interrupt_agent", json!({"target":id})).await;
    }
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn process_restart_reattaches_completed_agent_for_a_new_turn() {
    let directory = tempfile::tempdir().unwrap();
    let parent_path = directory.path().join("parent.jsonl");
    let (manager, root) = root(
        TestFactory::new([ScriptedTurn::Text("before restart".into())]),
        &directory,
    )
    .await;
    root.current()
        .prompt("initialize persisted parent")
        .await
        .unwrap();
    let spawn = invoke(
        &root,
        "spawn_agent",
        json!({"agent":"reviewer","task":"finish once","detached":true}),
    )
    .await;
    let agent_id = tool_details(&spawn)["agentId"]
        .as_str()
        .unwrap()
        .to_string();
    let child_session_id = tool_details(&spawn)["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let first = invoke(
        &root,
        "wait_agent",
        json!({"targets":[agent_id],"mode":"all","timeoutMs":2000}),
    )
    .await;
    assert_eq!(
        tool_details(&first)["agents"][0]["lastReport"]["summary"],
        "before restart"
    );
    manager.shutdown().await.unwrap();
    drop(root);

    let factory = TestFactory::new([ScriptedTurn::Text("after restart".into())]);
    let providers = factory.providers.clone();
    let runtimes = Arc::clone(&factory.runtimes);
    let manager = MultiSessionManager::new(factory);
    let root = TestSession {
        session: manager
            .open_session(&parent_path, Default::default())
            .await
            .unwrap(),
        runtimes,
    };
    let restored = wait_for_agent_state(&root, &agent_id, "idle").await;
    assert_eq!(restored["childSessionId"], child_session_id);
    assert_eq!(restored["lastReport"]["summary"], "before restart");
    assert_eq!(
        providers
            .lock()
            .unwrap()
            .iter()
            .filter(|(depth, _)| *depth > 0)
            .map(|(_, provider)| provider.requests().len())
            .sum::<usize>(),
        0,
        "reattaching an idle child must not start a provider turn"
    );

    invoke(
        &root,
        "followup_task",
        json!({"target":agent_id,"task":"continue safely"}),
    )
    .await;
    let completed = wait_for_agent_state(&root, &agent_id, "idle").await;
    assert_eq!(completed["childSessionId"], child_session_id);
    assert_eq!(completed["lastReport"]["summary"], "after restart");
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn process_restart_interrupts_running_turn_but_replays_queued_launches_only() {
    let directory = tempfile::tempdir().unwrap();
    let parent_path = directory.path().join("parent.jsonl");
    let (manager, root) = root(TestFactory::new([ScriptedTurn::WaitForAbort]), &directory).await;
    root.current()
        .prompt("initialize persisted parent")
        .await
        .unwrap();
    let mut ids = Vec::new();
    for index in 0..9 {
        let spawn = invoke(
            &root,
            "spawn_agent",
            json!({"agent":"reviewer","task":format!("restart task {index}"),"detached":true}),
        )
        .await;
        ids.push(
            tool_details(&spawn)["agentId"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    let before = invoke(&root, "list_agents", json!({})).await;
    assert_eq!(tool_details(&before)["agents"][0]["state"], "running");
    assert_eq!(tool_details(&before)["agents"][8]["state"], "queued");

    // Drop without lifecycle shutdown to leave the last durable running/queued
    // checkpoints exactly as a terminated process would.
    drop(root);
    drop(manager);
    tokio::task::yield_now().await;

    let factory = TestFactory::new([ScriptedTurn::Text("recovered queued task".into())]);
    let providers = factory.providers.clone();
    let runtimes = Arc::clone(&factory.runtimes);
    let manager = MultiSessionManager::new(factory);
    let root = TestSession {
        session: manager
            .open_session(&parent_path, Default::default())
            .await
            .unwrap(),
        runtimes,
    };
    let interrupted = wait_for_agent_state(&root, &ids[0], "interrupted").await;
    assert_eq!(interrupted["lastReport"]["outcome"], "interrupted");
    assert!(
        interrupted["lastReport"]["summary"]
            .as_str()
            .unwrap()
            .contains("No tool call was replayed")
    );
    let queued = wait_for_agent_state(&root, &ids[8], "idle").await;
    assert_eq!(queued["lastReport"]["summary"], "recovered queued task");
    assert_eq!(
        providers
            .lock()
            .unwrap()
            .iter()
            .filter(|(depth, _)| *depth > 0)
            .map(|(_, provider)| provider.requests().len())
            .sum::<usize>(),
        1,
        "only the never-started queued launch may execute after restart"
    );
    manager.shutdown().await.unwrap();
}

#[test]
fn old_workflow_and_supervisor_tools_are_not_registered() {
    let runtime = PiRuntime::builder()
        .plugin(SubagentsPlugin::default())
        .build()
        .unwrap();
    for old in [
        "subagent",
        "subagent_workflow",
        "contact_supervisor",
        "subagent_supervisor",
        "bg_wait",
    ] {
        assert!(
            runtime.tool_specs().iter().all(|tool| tool.name != old),
            "{old}"
        );
    }
}

#[tokio::test]
async fn followup_task_preserves_narrowed_child_skills_across_turns_and_restart() {
    use pi_plugin_skills::{SkillLoaderOptions, SkillsPlugin};
    use pi_plugin_subagents::SubagentSkillPromptProjector;

    #[derive(Clone)]
    struct SkillTestFactory {
        subagents: SubagentRuntime,
        binding: PluginContextBinding,
        providers: RecordedProviders,
        runtimes: RecordedRuntimes,
        agent_dir: PathBuf,
        turns_by_call: Arc<Mutex<Vec<ScriptedTurn>>>,
    }

    #[async_trait]
    impl SessionGenerationFactory for SkillTestFactory {
        fn session_registered(&self, session: &pi_session::PiSession) {
            self.binding.bind(session.clone());
        }

        async fn prepare_generation(
            &self,
            request: SessionGenerationRequest,
        ) -> Result<PreparedSessionGeneration, SessionError> {
            let initial_state = request.initial_state;
            let cwd = request.cwd;
            let depth = request
                .session_path
                .components()
                .filter(|component| component.as_os_str() == "isolated")
                .count();
            let turns = if depth == 0 {
                vec![ScriptedTurn::Text("parent".into())]
            } else {
                self.turns_by_call.lock().unwrap().clone()
            };
            let provider_plugin = ScriptedProviderPlugin::scripted(turns);
            self.providers
                .lock()
                .unwrap()
                .push((depth, provider_plugin.provider()));
            let plugin_context = Arc::new(PiPluginContext::new(
                PresentationMode::Print,
                true,
                self.binding.clone(),
            ));
            let context_access: Arc<dyn PluginContext> = plugin_context.clone();
            let loader_options = SubagentLoaderOptions::new(&cwd, &self.agent_dir);
            let subagents = SubagentsPlugin::load(self.subagents.clone(), loader_options)
                .map_err(|error| SessionError::Runtime(error.to_string()))?;
            let mut skill_options = SkillLoaderOptions::new(&cwd, &self.agent_dir);
            skill_options.include_defaults = false;
            let skills = SkillsPlugin::load_with_prompt_projector(
                skill_options,
                Arc::new(SubagentSkillPromptProjector::new(self.subagents.clone())),
            );
            let (provider_id, model_id, thinking_level, active_tools) =
                initial_state.as_ref().map_or_else(
                    || {
                        (
                            ProviderId::new("scripted"),
                            ModelId::new("test"),
                            pi_core::ThinkingLevel::Off,
                            vec![
                                "read".to_string(),
                                "grep".to_string(),
                                "spawn_agent".to_string(),
                                "followup_task".to_string(),
                                "wait_agent".to_string(),
                                "list_agents".to_string(),
                            ],
                        )
                    },
                    |state| {
                        (
                            state.model.provider.clone(),
                            state.model.model_id.clone(),
                            state.thinking_level,
                            state.active_tools.clone(),
                        )
                    },
                );
            let runtime = request
                .generation_overlay
                .apply_to(PiRuntime::builder())
                .plugin_context(context_access)
                .provider_plugin(provider_plugin)
                .provider_plugin(TestModelCatalogPlugin)
                .plugin(skills)
                .plugin(subagents)
                .plugin(ReadPlugin)
                .plugin(GrepPlugin)
                .system_prompt(pi_runtime::SystemPrompt::Final(
                    "You are a coding assistant.\n\n<cwd>\n/repo\n</cwd>".into(),
                ))
                .agent_options(AgentOptions {
                    provider_id,
                    model_id,
                    thinking_level,
                    active_tools,
                    cwd,
                    ..AgentOptions::default()
                })
                .build()?;
            let captured = runtime.clone();
            let runtimes = Arc::clone(&self.runtimes);
            Ok(
                PreparedSessionGeneration::new(runtime, AgentSessionOptions::default())
                    .bind_session(move |session| {
                        runtimes
                            .lock()
                            .unwrap()
                            .insert(session.history().id().to_owned(), captured);
                        plugin_context.bind_generation_session(session);
                    }),
            )
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let parent_skill_dir = agent_dir.join("skills/parent-only-skill");
    std::fs::create_dir_all(&parent_skill_dir).unwrap();
    std::fs::write(
        parent_skill_dir.join("SKILL.md"),
        "---\nname: parent-only-skill\ndescription: Parent global skill\n---\nParent body.",
    )
    .unwrap();
    let private_skill_dir = directory.path().join("private-skills/child-private-skill");
    std::fs::create_dir_all(&private_skill_dir).unwrap();
    std::fs::write(
        private_skill_dir.join("SKILL.md"),
        "---\nname: child-private-skill\ndescription: Child private skill\n---\nChild body.",
    )
    .unwrap();
    let agents_dir = agent_dir.join("agents");
    std::fs::create_dir_all(&agents_dir).unwrap();
    std::fs::write(
        agents_dir.join("specialist.md"),
        format!(
            "---\nname: specialist\ndescription: Narrow skill child\ntools: read, grep\ninheritSkills: false\nskills: child-private-skill\nskillPath: {}\n---\nUse your narrow skill.",
            directory.path().join("private-skills").display()
        ),
    )
    .unwrap();

    let parent_path = directory.path().join("parent.jsonl");
    let factory = SkillTestFactory {
        subagents: SubagentRuntime::default(),
        binding: PluginContextBinding::new(),
        providers: Arc::default(),
        runtimes: Arc::default(),
        agent_dir: agent_dir.clone(),
        turns_by_call: Arc::new(Mutex::new(vec![
            ScriptedTurn::Text("turn one".into()),
            ScriptedTurn::Text("turn two".into()),
        ])),
    };
    let providers = Arc::clone(&factory.providers);
    let runtimes = Arc::clone(&factory.runtimes);
    let manager = MultiSessionManager::new(factory);
    let root = TestSession {
        session: manager
            .create_session(pi_session::CreateSessionOptions::new(
                directory.path(),
                &parent_path,
            ))
            .await
            .unwrap(),
        runtimes,
    };
    root.current()
        .prompt("initialize persisted parent")
        .await
        .unwrap();

    let spawn = invoke(
        &root,
        "spawn_agent",
        json!({"agent":"specialist","task":"first check","detached":true}),
    )
    .await;
    let agent_id = tool_details(&spawn)["agentId"]
        .as_str()
        .unwrap()
        .to_string();
    wait_for_agent_state(&root, &agent_id, "idle").await;

    invoke(
        &root,
        "followup_task",
        json!({"target":agent_id,"task":"second check"}),
    )
    .await;
    wait_for_agent_state(&root, &agent_id, "idle").await;

    let child_prompts_before_restart: Vec<String> = providers
        .lock()
        .unwrap()
        .iter()
        .filter(|(depth, _)| *depth > 0)
        .flat_map(|(_, provider)| {
            provider
                .requests()
                .into_iter()
                .map(|request| request.system_prompt)
        })
        .collect();
    assert_eq!(child_prompts_before_restart.len(), 2);
    for prompt in &child_prompts_before_restart {
        assert!(!prompt.contains("parent-only-skill"), "{prompt}");
        assert!(prompt.contains("child-private-skill"), "{prompt}");
        assert!(prompt.contains("<cwd>\n/repo\n</cwd>"), "{prompt}");
    }
    assert_eq!(
        child_prompts_before_restart[0],
        child_prompts_before_restart[1]
    );

    manager.shutdown().await.unwrap();
    drop(root);

    let restart_factory = SkillTestFactory {
        subagents: SubagentRuntime::default(),
        binding: PluginContextBinding::new(),
        providers: Arc::default(),
        runtimes: Arc::default(),
        agent_dir,
        turns_by_call: Arc::new(Mutex::new(vec![ScriptedTurn::Text("turn three".into())])),
    };
    let restart_providers = Arc::clone(&restart_factory.providers);
    let restart_runtimes = Arc::clone(&restart_factory.runtimes);
    let manager = MultiSessionManager::new(restart_factory);
    let root = TestSession {
        session: manager
            .open_session(&parent_path, Default::default())
            .await
            .unwrap(),
        runtimes: restart_runtimes,
    };
    wait_for_agent_state(&root, &agent_id, "idle").await;
    invoke(
        &root,
        "followup_task",
        json!({"target":agent_id,"task":"third check after restart"}),
    )
    .await;
    wait_for_agent_state(&root, &agent_id, "idle").await;

    let child_prompts_after_restart: Vec<String> = restart_providers
        .lock()
        .unwrap()
        .iter()
        .filter(|(depth, _)| *depth > 0)
        .flat_map(|(_, provider)| {
            provider
                .requests()
                .into_iter()
                .map(|request| request.system_prompt)
        })
        .collect();
    assert_eq!(child_prompts_after_restart.len(), 1);
    assert_eq!(
        child_prompts_after_restart[0],
        child_prompts_before_restart[0]
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn v2_checkpoints_omit_repeated_profile_bodies_and_read_legacy_v1_checkpoints() {
    let directory = tempfile::tempdir().unwrap();
    let (manager, root_session) = root(
        TestFactory::new([
            ScriptedTurn::Text("first done".into()),
            ScriptedTurn::Text("second done".into()),
        ]),
        &directory,
    )
    .await;
    root_session
        .current()
        .prompt("initialize persisted parent")
        .await
        .unwrap();
    let spawn = invoke(
        &root_session,
        "spawn_agent",
        json!({"agent":"reviewer","task":"inspect once","detached":true}),
    )
    .await;
    let agent_id = tool_details(&spawn)["agentId"]
        .as_str()
        .unwrap()
        .to_string();
    wait_for_agent_state(&root_session, &agent_id, "idle").await;
    invoke(
        &root_session,
        "followup_task",
        json!({"target":agent_id,"task":"inspect twice"}),
    )
    .await;
    wait_for_agent_state(&root_session, &agent_id, "idle").await;

    let checkpoints: Vec<Value> = root_session
        .current()
        .history()
        .load()
        .unwrap()
        .entries
        .into_iter()
        .filter_map(|record| {
            let value = serde_json::to_value(record).ok()?;
            (value.get("customType").and_then(Value::as_str) == Some("pi.subagents.agent"))
                .then(|| value["data"].clone())
        })
        .collect();
    assert!(checkpoints.len() >= 4);
    assert_eq!(checkpoints[0]["version"], 2);
    assert_eq!(checkpoints[0]["kind"], "init");
    assert!(checkpoints[0]["agent"]["profile"]["instructions"].is_string());
    let init_bytes = serde_json::to_string(&checkpoints[0]).unwrap().len();
    for update in &checkpoints[1..] {
        assert_eq!(update["version"], 2);
        assert_eq!(update["kind"], "update");
        assert!(update.get("agent").is_none());
        assert!(update["patch"].get("profile").is_none());
        let update_bytes = serde_json::to_string(update).unwrap().len();
        assert!(
            update_bytes < init_bytes / 2,
            "expected slim delta ({update_bytes} bytes vs init {init_bytes} bytes)"
        );
    }
    let init_agent = checkpoints[0]["agent"].clone();
    manager.shutdown().await.unwrap();
    drop(root_session);

    // Verify legacy v1 full-snapshot checkpoints remain readable across restart.
    let legacy_dir = tempfile::tempdir().unwrap();
    let legacy_path = legacy_dir.path().join("legacy-v1.jsonl");
    let (legacy_manager, legacy_root) = root(
        TestFactory::new([ScriptedTurn::Text("unused".into())]),
        &legacy_dir,
    )
    .await;
    let legacy_session = legacy_manager
        .create_session(pi_session::CreateSessionOptions::new(
            legacy_dir.path(),
            &legacy_path,
        ))
        .await
        .unwrap();
    legacy_session
        .current()
        .prompt("materialize legacy root")
        .await
        .unwrap();
    let mut v1_agent = init_agent;
    v1_agent["id"] = json!("legacy-agent-1");
    v1_agent["rootSessionId"] = json!(legacy_session.id());
    v1_agent["parentSessionId"] = json!(legacy_session.id());
    v1_agent["childSessionId"] = Value::Null;
    v1_agent["childPath"] = Value::Null;
    v1_agent["state"] = json!("idle");
    v1_agent["task"] = json!("legacy task");
    v1_agent["lastReport"] = json!({
        "turnId": "legacy-turn",
        "outcome": "succeeded",
        "summary": "legacy v1 summary",
        "truncated": false,
        "usage": {
            "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
            "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0 }
        }
    });
    legacy_session
        .current()
        .append_custom_record(
            "pi.subagents.agent",
            Some(raw_json_value(&json!({
                "version": 1,
                "rootSessionId": legacy_session.id(),
                "agentId": "legacy-agent-1",
                "agent": v1_agent,
            }))),
        )
        .unwrap();
    drop(legacy_root);
    legacy_manager.shutdown().await.unwrap();

    let reopen_factory = TestFactory::new([ScriptedTurn::Text("after v1".into())]);
    let reopen_runtimes = Arc::clone(&reopen_factory.runtimes);
    let reopen_manager = MultiSessionManager::new(reopen_factory);
    let reopened = TestSession {
        session: reopen_manager
            .open_session(&legacy_path, Default::default())
            .await
            .unwrap(),
        runtimes: reopen_runtimes,
    };
    let recovered = wait_for_agent_state(&reopened, "legacy-agent-1", "idle").await;
    assert_eq!(recovered["lastReport"]["summary"], "legacy v1 summary");
    reopen_manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn generic_sdk_harness_supports_subagents_without_custom_session_registered() {
    use pi_core::ToolCall;
    use pi_sdk::{AgentHarness, CreateSessionOptions, ModelSelection};

    let directory = tempfile::tempdir().unwrap();
    let parent_path = directory.path().join("sdk-root.jsonl");
    let subagents = SubagentRuntime::default();
    let generation_index = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let harness = AgentHarness::builder(
        ModelSelection::new("scripted", "test"),
        "SDK orchestrator prompt",
    )
    .provider_plugin_factory({
        let generation_index = Arc::clone(&generation_index);
        move || {
            if generation_index.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                ScriptedProviderPlugin::scripted([
                    ScriptedTurn::Text("seeded parent".into()),
                    ScriptedTurn::Text("acknowledged child ping".into()),
                ])
            } else {
                ScriptedProviderPlugin::scripted([
                    ScriptedTurn::ToolCalls(vec![ToolCall::new(
                        "call-send",
                        "send_message",
                        raw_json_value(&json!({"target": "parent", "message": "SDK_CHILD_PING"})),
                    )]),
                    ScriptedTurn::Text("sdk turn one done".into()),
                ])
            }
        }
    })
    .provider_plugin_factory(|| TestModelCatalogPlugin)
    .plugin_factory({
        let subagents = subagents.clone();
        move || SubagentsPlugin::new(subagents.clone())
    })
    .plugin_factory(|| ReadPlugin)
    .plugin_factory(|| GrepPlugin)
    .plugin_factory(|| FindPlugin)
    .plugin_factory(|| LsPlugin)
    .build();

    let root = harness
        .sessions()
        .create_session(CreateSessionOptions::new(directory.path(), &parent_path))
        .await
        .unwrap();
    root.current().prompt("seed sdk parent").await.unwrap();

    let probe_runtime = PiRuntime::builder()
        .plugin(SubagentsPlugin::new(subagents.clone()))
        .build()
        .unwrap();
    let agent_runtime = probe_runtime.agent().runtime();
    let probe_reg = agent_runtime.registries();
    let spawn_tool = probe_reg.tool("spawn_agent").unwrap().clone();
    let wait_tool = probe_reg.tool("wait_agent").unwrap().clone();
    let context = pi_plugin::ToolContext::with_plugin_context(
        directory.path().to_path_buf(),
        pi_core::AbortHandle::new().1,
        pi_plugin::ContextParts::new(
            root.current()
                .plugin_context(pi_plugin::PluginContextScope::Base),
        ),
    );
    let (sink, _) = pi_plugin::ToolUpdateSink::channel();
    let spawned = spawn_tool
        .execute(
            context.clone(),
            ToolCallId::new("sdk-spawn"),
            raw_json_value(&json!({"agent": "reviewer", "task": "ping parent", "detached": true})),
            sink,
        )
        .await
        .unwrap();
    let agent_id = tool_details(&spawned)["agentId"]
        .as_str()
        .unwrap()
        .to_string();

    let (sink, _) = pi_plugin::ToolUpdateSink::channel();
    let settled_wait = wait_tool
        .execute(
            context,
            ToolCallId::new("sdk-wait-1"),
            raw_json_value(&json!({"targets": [agent_id], "mode": "all", "timeoutMs": 2000})),
            sink,
        )
        .await
        .unwrap();
    assert_eq!(
        tool_details(&settled_wait)["agents"][0]["lastReport"]["summary"],
        "sdk turn one done"
    );
    root.current().wait_for_idle().await;
    let parent_transcript =
        serde_json::to_string(&root.current().history().load().unwrap().entries).unwrap();
    assert!(parent_transcript.contains("SDK_CHILD_PING"));
    assert!(parent_transcript.contains("acknowledged child ping"));

    harness.sessions().shutdown().await.unwrap();
    drop(root);

    // Reopen through a fresh AgentHarness and verify followup_task works after restart.
    let subagents = SubagentRuntime::default();
    let harness = AgentHarness::builder(
        ModelSelection::new("scripted", "test"),
        "SDK orchestrator prompt",
    )
    .provider_plugin_factory(|| {
        ScriptedProviderPlugin::scripted([ScriptedTurn::Text("sdk turn two done".into())])
    })
    .provider_plugin_factory(|| TestModelCatalogPlugin)
    .plugin_factory({
        let subagents = subagents.clone();
        move || SubagentsPlugin::new(subagents.clone())
    })
    .plugin_factory(|| ReadPlugin)
    .plugin_factory(|| GrepPlugin)
    .plugin_factory(|| FindPlugin)
    .plugin_factory(|| LsPlugin)
    .build();
    let reopened = harness
        .sessions()
        .open_session(&parent_path, Default::default())
        .await
        .unwrap();
    let probe_runtime = PiRuntime::builder()
        .plugin(SubagentsPlugin::new(subagents.clone()))
        .build()
        .unwrap();
    let agent_runtime = probe_runtime.agent().runtime();
    let probe_reg = agent_runtime.registries();
    let followup_tool = probe_reg.tool("followup_task").unwrap().clone();
    let wait_tool = probe_reg.tool("wait_agent").unwrap().clone();
    let context = pi_plugin::ToolContext::with_plugin_context(
        directory.path().to_path_buf(),
        pi_core::AbortHandle::new().1,
        pi_plugin::ContextParts::new(
            reopened
                .current()
                .plugin_context(pi_plugin::PluginContextScope::Base),
        ),
    );
    let (sink, _) = pi_plugin::ToolUpdateSink::channel();
    followup_tool
        .execute(
            context.clone(),
            ToolCallId::new("sdk-followup"),
            raw_json_value(&json!({"target": agent_id, "task": "continue in sdk"})),
            sink,
        )
        .await
        .unwrap();
    let (sink, _) = pi_plugin::ToolUpdateSink::channel();
    let completed = wait_tool
        .execute(
            context,
            ToolCallId::new("sdk-wait-3"),
            raw_json_value(&json!({"targets": [agent_id], "mode": "all", "timeoutMs": 2000})),
            sink,
        )
        .await
        .unwrap();
    assert_eq!(
        tool_details(&completed)["agents"][0]["lastReport"]["summary"],
        "sdk turn two done"
    );
    harness.sessions().shutdown().await.unwrap();
}
