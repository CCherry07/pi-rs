use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_agent::AgentOptions;
use pi_core::{
    Environment, Message, PluginId, ToolCall, ToolCallId, ToolExecutionMode, ToolResult, ToolSpec,
};
use pi_plugin::{
    AgentPluginContext, BeforeAgentStartEvent, BeforeAgentStartPatch, MessageEndEvent,
    MessageEndPatch, Plugin, PluginError, RegisterContext, RegistriesBuilder, Tool, ToolContext,
    ToolDiscovery, ToolError, ToolExposure, ToolNamespace, ToolResultEvent, ToolResultPatch,
    ToolUpdateSink,
};
use pi_runtime::{PiRuntime, PreparedSystemPrompt, PromptContext, PromptOutput, SystemPrompt};
use pi_session::{
    AgentSession, AgentSessionOptions, CompactionSettings, HistoryError, InMemorySessionRepository,
    SessionEntry, SessionHeader, SessionJournalBackend, SessionMutation, SessionRepository,
};
use pi_test_support::{ScriptedProviderPlugin, ScriptedTurn};
use serde_json::value::RawValue;
use serde_json::{Value, json};

fn raw_json(value: Value) -> Arc<RawValue> {
    Arc::from(serde_json::value::to_raw_value(&value).unwrap())
}

#[derive(Clone)]
struct DiscoveryPlugin {
    observed: Arc<Mutex<Vec<Vec<String>>>>,
    patch_result: bool,
    result_error: bool,
}

#[pi_plugin::plugin]
impl Plugin for DiscoveryPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("discovery-fixture")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        for name in ["discover", "ordinary"] {
            context.register_tool(Arc::new(DiscoveryTool {
                name,
                observed: Arc::clone(&self.observed),
                result_error: self.result_error,
            }))?;
        }
        for name in ["alpha", "beta"] {
            context.register_tool_with_discovery(
                Arc::new(DiscoveryTool {
                    name,
                    observed: Arc::clone(&self.observed),
                    result_error: false,
                }),
                ToolDiscovery {
                    origin: Default::default(),
                    exposure: ToolExposure::Deferred,
                    namespace: Some(ToolNamespace {
                        name: "fixture".into(),
                        aliases: Vec::new(),
                        description: Some("Deferred fixture tools".into()),
                        instructions: None,
                    }),
                },
            )?;
        }
        Ok(())
    }

    async fn before_agent_start(
        &self,
        _context: AgentPluginContext,
        event: BeforeAgentStartEvent,
    ) -> Result<BeforeAgentStartPatch, PluginError> {
        Ok(BeforeAgentStartPatch {
            prompt_state: None,
            prompt_contributions: Vec::new(),
            system_prompt: Some(format!("{}:hook", event.system_prompt)),
            ..BeforeAgentStartPatch::default()
        })
    }

    async fn message_end(
        &self,
        _context: AgentPluginContext,
        event: MessageEndEvent,
    ) -> Result<MessageEndPatch, PluginError> {
        if self.patch_result
            && let Message::ToolResult(result) = event.message
            && result.tool_name == "discover"
        {
            let mut result = result.as_ref().clone();
            result.added_tool_names = Some(vec![
                "beta".into(),
                "ordinary".into(),
                "missing".into(),
                "beta".into(),
            ]);
            return Ok(MessageEndPatch {
                message: Some(Message::tool_result(result)),
            });
        }
        Ok(MessageEndPatch::default())
    }
}

struct DiscoveryTool {
    name: &'static str,
    observed: Arc<Mutex<Vec<Vec<String>>>>,
    result_error: bool,
}

#[async_trait]
impl Tool for DiscoveryTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: self.name.into(),
            label: self.name.into(),
            description: self.name.into(),
            parameters: raw_json(json!({"type":"object"})),
            execution_mode: ToolExecutionMode::Sequential,
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
        }
    }

    async fn execute(
        &self,
        context: ToolContext,
        _id: ToolCallId,
        _input: Arc<RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        self.observed.lock().unwrap().push(
            context
                .discoverable_tools()
                .iter()
                .map(|tool| tool.spec.name.clone())
                .collect(),
        );
        let mut result = ToolResult::text("discovered");
        if self.name == "discover" {
            result.added_tool_names = Some(vec![
                "alpha".into(),
                "beta".into(),
                "ordinary".into(),
                "missing".into(),
                "alpha".into(),
            ]);
            result.is_error = self.result_error;
        }
        Ok(result)
    }
}

fn fixture(patch_result: bool, result_error: bool) -> DiscoveryPlugin {
    DiscoveryPlugin {
        observed: Arc::new(Mutex::new(Vec::new())),
        patch_result,
        result_error,
    }
}

fn runtime(plugin: DiscoveryPlugin, provider: ScriptedProviderPlugin) -> PiRuntime {
    PiRuntime::builder()
        .plugin(plugin)
        .provider(provider)
        .agent_options(AgentOptions {
            active_tools: vec!["discover".into()],
            ..AgentOptions::default()
        })
        .system_prompt(SystemPrompt::dynamic(|_: &Environment| {
            Ok(PreparedSystemPrompt::new(|context: PromptContext<'_>| {
                Ok(PromptOutput::new(
                    context
                        .active_tools
                        .iter()
                        .map(|tool| tool.name.as_str())
                        .collect::<Vec<_>>()
                        .join(","),
                ))
            }))
        }))
        .build()
        .unwrap()
}

fn options() -> AgentSessionOptions {
    AgentSessionOptions::default().compaction(CompactionSettings {
        enabled: false,
        ..CompactionSettings::default()
    })
}

#[test]
fn discovery_catalog_and_activation_respect_frozen_execution_scopes() {
    let (_, registry) = RegistriesBuilder::new()
        .register_plugins(vec![Arc::new(fixture(false, false))])
        .unwrap();
    assert_eq!(
        registry
            .default_tool_specs()
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["discover", "ordinary"]
    );
    assert_eq!(
        registry
            .discoverable_tools(&["beta".into()])
            .iter()
            .map(|tool| tool.spec.name.as_str())
            .collect::<Vec<_>>(),
        ["alpha"]
    );
    let scoped = registry.scope_tool_execution(&["discover".into()], "restricted test");
    assert!(scoped.discoverable_tools(&[]).is_empty());
    assert!(
        scoped
            .tool_additions(&["alpha".into(), "beta".into()], &[])
            .is_empty()
    );
    assert!(
        scoped.tool("alpha").is_some(),
        "scope retains its guarded schema"
    );
    let restricted = registry.restrict_tools(&["alpha".into()]).unwrap();
    assert_eq!(restricted.tool_infos().len(), 1);
    assert_eq!(
        restricted.tool_additions(&["alpha".into(), "beta".into()], &[]),
        ["alpha"]
    );
}

#[tokio::test]
async fn final_discoveries_change_next_request_and_persist_normal_loadouts() {
    let repo = InMemorySessionRepository::new();
    let plugin = fixture(true, false);
    let observed = Arc::clone(&plugin.observed);
    let provider = ScriptedProviderPlugin::scripted([
        ScriptedTurn::ToolCalls(vec![ToolCall::new(
            "search",
            "discover",
            raw_json(json!({})),
        )]),
        ScriptedTurn::ToolCalls(vec![ToolCall::new("use", "beta", raw_json(json!({})))]),
        ScriptedTurn::Text("done".into()),
        ScriptedTurn::Text("another prompt".into()),
    ]);
    let requests = provider.provider();
    let built = runtime(plugin, provider);
    let session = AgentSession::create_with_spec(
        built,
        repo.create_backend_spec("discovery").unwrap(),
        options(),
    )
    .await
    .unwrap();
    session.prompt("discover").await.unwrap();
    assert_eq!(session.snapshot().agent.active_tools, ["discover", "beta"]);
    assert_eq!(session.snapshot().agent.system_prompt, "discover,beta");
    let sent = requests.requests();
    assert_eq!(
        sent[0]
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["discover"]
    );
    assert_eq!(
        sent[1]
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["discover", "beta"]
    );
    assert_eq!(sent[0].system_prompt, "discover:hook");
    assert_eq!(sent[1].system_prompt, "discover:hook");
    assert_eq!(
        *observed.lock().unwrap(),
        [vec!["alpha", "beta"], vec!["alpha"]]
    );
    let document = session.history().load().unwrap();
    let loaded = document.entries.iter().position(|entry| matches!(entry.entry.as_ref(), SessionEntry::ActiveToolsChange(change) if change.active_tool_names == ["discover", "beta"])).unwrap();
    assert!(
        matches!(document.entries[loaded - 1].entry.as_ref(), SessionEntry::Message(message) if matches!(message.message.as_standard(), Some(Message::ToolResult(result)) if result.tool_name == "discover"))
    );
    session.prompt("again").await.unwrap();
    assert_eq!(requests.requests()[3].system_prompt, "discover,beta:hook");
    session.shutdown().await;

    let reopened = AgentSession::open_store(
        runtime(fixture(false, false), ScriptedProviderPlugin::scripted([])),
        repo.open("discovery").unwrap(),
        options(),
    )
    .await
    .unwrap();
    assert_eq!(reopened.snapshot().agent.active_tools, ["discover", "beta"]);
    reopened.set_active_tools(["discover"]).unwrap();
    reopened.shutdown().await;
    let reopened = AgentSession::open_store(
        runtime(fixture(false, false), ScriptedProviderPlugin::scripted([])),
        repo.open("discovery").unwrap(),
        options(),
    )
    .await
    .unwrap();
    assert_eq!(
        reopened.snapshot().agent.active_tools,
        ["discover"],
        "history additions do not override later explicit selection"
    );
}

#[tokio::test]
async fn failed_results_do_not_activate_deferred_tools() {
    let runtime = runtime(
        fixture(false, true),
        ScriptedProviderPlugin::scripted([
            ScriptedTurn::ToolCalls(vec![ToolCall::new(
                "search",
                "discover",
                raw_json(json!({})),
            )]),
            ScriptedTurn::Text("failed".into()),
        ]),
    );
    let session = AgentSession::create_ephemeral(runtime, options())
        .await
        .unwrap();
    session.prompt("discover").await.unwrap();
    assert_eq!(session.snapshot().agent.active_tools, ["discover"]);
    assert_eq!(
        session
            .history()
            .load()
            .unwrap()
            .entries
            .iter()
            .filter(|entry| { matches!(entry.entry.as_ref(), SessionEntry::ActiveToolsChange(_)) })
            .count(),
        0
    );
}

#[tokio::test]
async fn sequential_searches_see_prior_discoveries_in_the_same_batch() {
    let plugin = fixture(false, false);
    let observed = Arc::clone(&plugin.observed);
    let runtime = runtime(
        plugin,
        ScriptedProviderPlugin::scripted([
            ScriptedTurn::ToolCalls(vec![
                ToolCall::new("first", "discover", raw_json(json!({}))),
                ToolCall::new("second", "discover", raw_json(json!({}))),
            ]),
            ScriptedTurn::Text("done".into()),
        ]),
    );
    let session = AgentSession::create_ephemeral(runtime, options())
        .await
        .unwrap();
    session.prompt("discover twice").await.unwrap();
    assert_eq!(
        *observed.lock().unwrap(),
        [vec!["alpha", "beta"], Vec::<&str>::new()]
    );
    assert_eq!(
        session.snapshot().agent.active_tools,
        ["discover", "alpha", "beta"]
    );
    assert_eq!(
        session
            .history()
            .load()
            .unwrap()
            .entries
            .iter()
            .filter(|entry| { matches!(entry.entry.as_ref(), SessionEntry::ActiveToolsChange(_)) })
            .count(),
        1
    );
}

struct FaultyJournalBackend {
    fail_writes: Arc<AtomicBool>,
    materialized: bool,
}

impl SessionJournalBackend for FaultyJournalBackend {
    fn append_mutations(&mut self, _mutations: &[SessionMutation]) -> Result<(), HistoryError> {
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err(HistoryError::Io(std::io::Error::other(
                "simulated journal write failure",
            )));
        }
        Ok(())
    }

    fn materialize(&mut self, _header: &SessionHeader) -> Result<bool, HistoryError> {
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err(HistoryError::Io(std::io::Error::other(
                "simulated journal materialize failure",
            )));
        }
        let newly_materialized = !self.materialized;
        self.materialized = true;
        Ok(newly_materialized)
    }

    fn is_materialized(&self) -> bool {
        self.materialized
    }
}

struct BreakJournal {
    fail_writes: Arc<AtomicBool>,
}

#[pi_plugin::plugin]
impl Plugin for BreakJournal {
    fn id(&self) -> PluginId {
        PluginId::new("break-discovery-journal")
    }

    async fn tool_result(
        &self,
        _context: AgentPluginContext,
        event: ToolResultEvent,
    ) -> Result<ToolResultPatch, PluginError> {
        if event.tool_call.name == "discover" {
            self.fail_writes.store(true, Ordering::SeqCst);
        }
        Ok(ToolResultPatch::default())
    }
}

#[tokio::test]
async fn failed_discovery_write_restores_the_saved_selection_before_settlement() {
    let fail_writes = Arc::new(AtomicBool::new(false));
    let provider = ScriptedProviderPlugin::scripted([
        ScriptedTurn::ToolCalls(vec![ToolCall::new(
            "search",
            "discover",
            raw_json(json!({})),
        )]),
        ScriptedTurn::Text("must not request after failed persistence".into()),
    ]);
    let requests = provider.provider();
    let runtime = PiRuntime::builder()
        .plugin(fixture(false, false))
        .plugin(BreakJournal {
            fail_writes: Arc::clone(&fail_writes),
        })
        .provider(provider)
        .agent_options(AgentOptions {
            active_tools: vec!["discover".into()],
            ..AgentOptions::default()
        })
        .build()
        .unwrap();
    let session = AgentSession::create_with_backend(
        runtime,
        Box::new(FaultyJournalBackend {
            fail_writes,
            materialized: false,
        }),
        options(),
    )
    .await
    .unwrap();
    assert!(session.prompt("discover").await.is_err());
    assert_eq!(requests.requests().len(), 1);
    assert_eq!(session.snapshot().agent.active_tools, ["discover"]);
    assert_eq!(
        session
            .history()
            .load()
            .unwrap()
            .entries
            .iter()
            .filter(|entry| { matches!(entry.entry.as_ref(), SessionEntry::ActiveToolsChange(_)) })
            .count(),
        0
    );
}

#[tokio::test]
async fn a_failed_discovery_prompt_refresh_is_retried_before_the_next_provider_request() {
    let fail_render = Arc::new(AtomicBool::new(true));
    let provider = ScriptedProviderPlugin::scripted([
        ScriptedTurn::ToolCalls(vec![ToolCall::new(
            "search",
            "discover",
            raw_json(json!({})),
        )]),
        ScriptedTurn::Text("loaded".into()),
        ScriptedTurn::Text("next".into()),
    ]);
    let requests = provider.provider();
    let runtime = PiRuntime::builder()
        .plugin(fixture(false, false))
        .provider(provider)
        .agent_options(AgentOptions {
            active_tools: vec!["discover".into()],
            ..AgentOptions::default()
        })
        .system_prompt(SystemPrompt::dynamic({
            let fail_render = Arc::clone(&fail_render);
            move |_: &Environment| {
                let fail_render = Arc::clone(&fail_render);
                Ok(PreparedSystemPrompt::new(
                    move |context: PromptContext<'_>| {
                        if context.active_tools.len() > 1 && fail_render.load(Ordering::SeqCst) {
                            return Err("discovery prompt fixture failure".into());
                        }
                        Ok(PromptOutput::new(
                            context
                                .active_tools
                                .iter()
                                .map(|tool| tool.name.as_str())
                                .collect::<Vec<_>>()
                                .join(","),
                        ))
                    },
                ))
            }
        }))
        .build()
        .unwrap();
    let session = AgentSession::create_ephemeral(runtime, options())
        .await
        .unwrap();
    assert!(
        session
            .prompt("discover")
            .await
            .unwrap_err()
            .to_string()
            .contains("discovery prompt fixture failure")
    );
    assert_eq!(
        session.snapshot().agent.active_tools,
        ["discover", "alpha", "beta"],
        "the discovery batch committed before rendering failed"
    );
    assert!(session.prompt("still invalid").await.is_err());
    assert_eq!(
        requests.requests().len(),
        1,
        "a stale prompt must not reach the continuation provider"
    );
    fail_render.store(false, Ordering::SeqCst);
    session.prompt("retry after fixing renderer").await.unwrap();
    assert_eq!(
        pi_core::SystemMessage::fold(
            &requests.requests()[1].system_prompt,
            &requests.requests()[1].messages
        ),
        "discover,alpha,beta:hook"
    );
}
