use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi::{
    AgentHarness, AgentSessionOptions, CreateSessionOptions, InMemorySessionRepository,
    SessionRepository,
};
use pi_core::{
    ContentBlock, Message, ModelId, ModelSelection, PluginId, ProviderId, ToolCall, ToolCallId,
    ToolExecutionMode, ToolResult, ToolSpec,
};
use pi_plugin::{Plugin, RegisterContext, Tool, ToolContext, ToolError, ToolUpdateSink};
use pi_session::AutoRetrySettings;
use pi_test_support::{ScriptedProvider, ScriptedProviderPlugin, ScriptedTurn, raw_json_value};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const PROMPT: &str = "Answer order questions using lookup_order. Use only returned order facts.";
const ORDER_DOMAIN_KEY: &str = "orders.domain";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OrderDomain {
    tenant: String,
    catalog_dir: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LookupObservation {
    session_id: String,
    domain: Option<OrderDomain>,
    generation: usize,
}

#[derive(Clone, Default)]
struct Fixture {
    repo: InMemorySessionRepository,
    fail: Arc<AtomicBool>,
    instances: Arc<AtomicUsize>,
    providers: Arc<Mutex<Vec<Arc<ScriptedProvider>>>>,
    lookups: Arc<Mutex<Vec<LookupObservation>>>,
}

impl Fixture {
    fn harness(&self) -> AgentHarness {
        let orders = self.clone();
        let providers = Arc::clone(&self.providers);
        AgentHarness::builder(ModelSelection::new("scripted", "test"), PROMPT)
            .session_repository(self.repo.clone())
            .try_plugin(move || {
                if orders.fail.load(Ordering::SeqCst) {
                    return Err("order service configuration is invalid");
                }
                Ok(OrdersPlugin {
                    generation: orders.instances.fetch_add(1, Ordering::SeqCst) + 1,
                    lookups: Arc::clone(&orders.lookups),
                })
            })
            .provider_factory(move || {
                let plugin = ScriptedProviderPlugin::scripted([
                    ScriptedTurn::ToolCalls(vec![ToolCall::new(
                        "order-call",
                        "lookup_order",
                        raw_json_value(&json!({"orderId": "ORD-42"})),
                    )]),
                    ScriptedTurn::Text("Order ORD-42 has shipped.".into()),
                    ScriptedTurn::Text("The existing conversation is still usable.".into()),
                ]);
                providers.lock().unwrap().push(plugin.provider());
                plugin
            })
            .session_options(AgentSessionOptions::default().retry(AutoRetrySettings {
                enabled: false,
                ..AutoRetrySettings::default()
            }))
            .build()
    }

    fn provider(&self, index: usize) -> Arc<ScriptedProvider> {
        Arc::clone(&self.providers.lock().unwrap()[index])
    }
}

struct OrdersPlugin {
    generation: usize,
    lookups: Arc<Mutex<Vec<LookupObservation>>>,
}

#[pi_plugin::plugin]
impl Plugin for OrdersPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("orders")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_tool(Arc::new(OrderLookup {
            generation: self.generation,
            lookups: Arc::clone(&self.lookups),
        }))
    }
}

struct OrderLookup {
    generation: usize,
    lookups: Arc<Mutex<Vec<LookupObservation>>>,
}

#[async_trait]
impl Tool for OrderLookup {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: "lookup_order".into(),
            label: "Look up order".into(),
            description: "Returns an order's fulfillment status.".into(),
            parameters: raw_json_value(&json!({
                "type": "object",
                "properties": {"orderId": {"type": "string"}},
                "required": ["orderId"],
                "additionalProperties": false
            })),
            execution_mode: ToolExecutionMode::Parallel,
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
        }
    }

    async fn execute(
        &self,
        context: ToolContext,
        _call: ToolCallId,
        input: Arc<serde_json::value::RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        // Real managed-session capabilities must be bound before a domain tool executes.
        let snapshot = context.session.snapshot()?;
        let tool_domain: Option<OrderDomain> = context
            .env()
            .metadata(ORDER_DOMAIN_KEY)
            .map_err(|error| ToolError::Execution(error.to_string()))?;
        let session_domain: Option<OrderDomain> = context
            .session
            .env()
            .metadata(ORDER_DOMAIN_KEY)
            .map_err(|error| ToolError::Execution(error.to_string()))?;
        assert_eq!(tool_domain, session_domain);
        self.lookups.lock().unwrap().push(LookupObservation {
            session_id: snapshot.id().into(),
            domain: tool_domain,
            generation: self.generation,
        });
        let input: Value = serde_json::from_str(input.get())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        Ok(ToolResult::text(
            json!({"orderId": input["orderId"], "status": "shipped"}).to_string(),
        ))
    }
}

fn text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect()
}

fn order_domain(root: &std::path::Path, tenant: &str) -> OrderDomain {
    OrderDomain {
        tenant: tenant.into(),
        catalog_dir: root.join(tenant),
    }
}

#[tokio::test]
async fn order_tool_continues_and_resumes_without_coding_resources() {
    let directory = tempfile::tempdir().unwrap();
    let domain = order_domain(directory.path(), "orders");
    std::fs::create_dir_all(domain.catalog_dir.join(".pi/skills/leak")).unwrap();
    std::fs::write(domain.catalog_dir.join("AGENTS.md"), "CODING_CONTEXT_LEAK").unwrap();
    for name in ["settings.json", "models.json", "mcp.json", "plugins.json"] {
        std::fs::write(domain.catalog_dir.join(".pi").join(name), "invalid JSON").unwrap();
    }
    std::fs::write(
        domain.catalog_dir.join(".pi/skills/leak/SKILL.md"),
        "---\nname: leak\ndescription: Coding skill\n---\nCODING_SKILL_LEAK",
    )
    .unwrap();
    let fixture = Fixture::default();
    let harness = fixture.harness();
    let session_key = "order-session";
    let session = harness
        .sessions()
        .create_session(
            CreateSessionOptions::backend_spec(
                fixture.repo.create_backend_spec(session_key).unwrap(),
            )
            .metadata_entry(ORDER_DOMAIN_KEY, &domain)
            .unwrap(),
        )
        .await
        .unwrap();
    let id = session.current().history().id().to_owned();
    assert!(!session.current().history().is_materialized());
    assert!(fixture.repo.open(session_key).is_err());
    assert!(
        session
            .current()
            .execute_shell("printf unexpected", Default::default())
            .await
            .unwrap_err()
            .to_string()
            .contains("shell execution is not configured")
    );
    assert!(!session.current().history().is_materialized());
    session.current().prompt("Where is ORD-42?").await.unwrap();
    assert!(session.current().history().is_materialized());
    assert!(fixture.repo.open(session_key).is_ok());
    let requests = fixture.provider(0).requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.system_prompt, PROMPT);
        assert_eq!(request.tools.len(), 1);
        assert_eq!(request.tools[0].name, "lookup_order");
    }
    assert!(requests[1].messages.iter().any(|message| {
        matches!(message, Message::ToolResult(result) if !result.is_error && text(&result.content).contains("shipped"))
    }));
    assert!(
        session
            .current()
            .catalog()
            .resource_diagnostics()
            .is_empty()
    );
    assert!(session.current().catalog().command_specs().is_empty());
    assert_eq!(fixture.lookups.lock().unwrap()[0].session_id, id);
    assert_eq!(
        fixture.lookups.lock().unwrap()[0].domain.as_ref(),
        Some(&domain)
    );
    harness.sessions().shutdown().await.unwrap();

    let resumed_harness = fixture.harness();
    let resumed = resumed_harness
        .sessions()
        .open_session(session_key, Default::default())
        .await
        .unwrap();
    assert_eq!(resumed.current().history().id(), id);
    assert_eq!(
        resumed
            .current()
            .catalog()
            .env()
            .metadata::<OrderDomain>(ORDER_DOMAIN_KEY)
            .unwrap(),
        Some(domain)
    );
    resumed
        .current()
        .prompt("Check the order again.")
        .await
        .unwrap();
    let requests = fixture.provider(1).requests();
    assert!(requests[0].messages.iter().any(|message| {
        matches!(message, Message::Assistant(assistant) if text(&assistant.content).contains("has shipped"))
    }));
    assert_eq!(fixture.lookups.lock().unwrap()[1].session_id, id);
    resumed_harness.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn reload_rebuilds_plugins_and_retains_model_environment_and_conversation() {
    let directory = tempfile::tempdir().unwrap();
    let domain = order_domain(directory.path(), "orders");
    let fixture = Fixture::default();
    let harness = fixture.harness();
    let session = harness
        .sessions()
        .create_session(
            CreateSessionOptions::backend_spec(
                fixture.repo.create_backend_spec("reload-session").unwrap(),
            )
            .metadata_entry(ORDER_DOMAIN_KEY, &domain)
            .unwrap(),
        )
        .await
        .unwrap();
    session.current().prompt("Where is ORD-42?").await.unwrap();
    session
        .current()
        .set_model(ProviderId::new("scripted"), ModelId::new("custom-model"))
        .unwrap();
    let previous = session.current();
    session.reload().await.unwrap();
    assert!(!Arc::ptr_eq(&previous, &session.current()));
    assert_eq!(fixture.instances.load(Ordering::SeqCst), 2);
    assert_eq!(session.current().history().id(), previous.history().id());
    assert_eq!(
        session
            .current()
            .catalog()
            .env()
            .metadata::<OrderDomain>(ORDER_DOMAIN_KEY)
            .unwrap(),
        Some(domain.clone())
    );
    assert_eq!(
        session.current().snapshot().agent.model_id.as_str(),
        "custom-model"
    );
    session.current().prompt("Look it up again.").await.unwrap();
    assert_eq!(
        fixture.provider(1).requests()[0].model.as_str(),
        "custom-model"
    );
    assert_eq!(fixture.lookups.lock().unwrap()[1].generation, 2);
    assert_eq!(
        fixture.lookups.lock().unwrap()[1].domain.as_ref(),
        Some(&domain)
    );

    fixture.fail.store(true, Ordering::SeqCst);
    let previous = session.current();
    let saved = previous.history().encode_jsonl().unwrap();
    assert!(
        session
            .reload()
            .await
            .unwrap_err()
            .to_string()
            .contains("order service configuration")
    );
    assert!(Arc::ptr_eq(&previous, &session.current()));
    assert_eq!(previous.history().encode_jsonl().unwrap(), saved);
    session.current().prompt("Continue.").await.unwrap();
    assert_eq!(fixture.provider(1).requests().len(), 3);
    harness.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn unsaved_reload_stays_in_memory_and_sessions_have_distinct_capabilities() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = Fixture::default();
    let harness = fixture.harness();
    let first_domain = order_domain(directory.path(), "first");
    let second_domain = order_domain(directory.path(), "second");
    let first = harness
        .sessions()
        .create_session(
            CreateSessionOptions::backend_spec(fixture.repo.create_backend_spec("first").unwrap())
                .metadata_entry(ORDER_DOMAIN_KEY, &first_domain)
                .unwrap(),
        )
        .await
        .unwrap();
    let id = first.current().history().id().to_owned();
    first.reload().await.unwrap();
    assert!(!first.current().history().is_materialized());
    assert!(fixture.repo.open("first").is_err());
    assert_eq!(first.current().history().id(), id);
    let second = harness
        .sessions()
        .create_session(
            CreateSessionOptions::backend_spec(fixture.repo.create_backend_spec("second").unwrap())
                .metadata_entry(ORDER_DOMAIN_KEY, &second_domain)
                .unwrap(),
        )
        .await
        .unwrap();
    first.current().prompt("Check my order.").await.unwrap();
    second.current().prompt("Check my order.").await.unwrap();
    let lookups = fixture.lookups.lock().unwrap().clone();
    assert_eq!(lookups[0].session_id, id);
    assert_eq!(lookups[1].session_id, second.current().history().id());
    assert_ne!(lookups[0].session_id, lookups[1].session_id);
    assert_ne!(lookups[0].domain, lookups[1].domain);
    harness.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn missing_provider_fails_before_creating_a_resume_entry() {
    let repo = InMemorySessionRepository::new();
    let harness = AgentHarness::builder(ModelSelection::new("missing", "model"), "Explicit prompt")
        .session_repository(repo.clone())
        .build();
    let result = harness
        .sessions()
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("never-created").unwrap(),
        ))
        .await;
    assert!(
        result
            .err()
            .unwrap()
            .to_string()
            .contains("provider missing is not registered")
    );
    assert!(repo.list().unwrap().is_empty());
    assert!(harness.sessions().sessions().is_empty());
}

#[tokio::test]
async fn explicit_tool_selection_and_later_changes_survive_reload() {
    let harness = AgentHarness::builder(ModelSelection::new("scripted", "test"), PROMPT)
        .plugin_factory(|| OrdersPlugin {
            generation: 1,
            lookups: Arc::default(),
        })
        .provider_factory(|| ScriptedProviderPlugin::scripted([]))
        .active_tools(Vec::new())
        .build();
    let session = harness
        .sessions()
        .create_session(CreateSessionOptions::ephemeral())
        .await
        .unwrap();
    assert!(session.current().snapshot().agent.active_tools.is_empty());
    session.reload().await.unwrap();
    assert!(session.current().snapshot().agent.active_tools.is_empty());
    session
        .current()
        .set_active_tools(["lookup_order"])
        .unwrap();
    session.reload().await.unwrap();
    assert_eq!(
        session.current().snapshot().agent.active_tools,
        ["lookup_order"]
    );
    harness.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn initial_model_options_apply_before_the_first_request_and_reload_keeps_live_selection() {
    let repo = InMemorySessionRepository::new();
    let providers = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&providers);
    let harness = AgentHarness::builder(ModelSelection::new("scripted", "fallback"), PROMPT)
        .session_repository(repo.clone())
        .session_options(AgentSessionOptions::default().initial_model(
            pi_session::InitialModelRequest::default().requested("scripted", "requested"),
        ))
        .provider_factory(move || {
            let plugin = ScriptedProviderPlugin::scripted([ScriptedTurn::Text("done".into())]);
            recorded.lock().unwrap().push(plugin.provider());
            plugin
        })
        .build();
    let session = harness
        .sessions()
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("requested").unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(
        session.current().snapshot().agent.model_id.as_str(),
        "requested"
    );
    assert!(!session.current().history().is_materialized());
    assert!(repo.open("requested").is_err());
    session.current().prompt("first turn").await.unwrap();
    assert_eq!(
        providers.lock().unwrap()[0].requests()[0].model.as_str(),
        "requested"
    );
    session
        .current()
        .set_model("scripted".into(), "live".into())
        .unwrap();
    session.reload().await.unwrap();
    assert_eq!(session.current().snapshot().agent.model_id.as_str(), "live");
    harness.sessions().shutdown().await.unwrap();
}
