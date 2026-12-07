use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_agent::AgentOptions;
use pi_core::{Environment, ToolCall, ToolCallId, ToolResult, ToolSpec};
use pi_plugin::{
    NewSessionOptions, Plugin, PluginId, RegisterContext, Tool, ToolContext, ToolError,
    ToolUpdateSink,
};
use pi_runtime::PiRuntime;
use pi_session::{
    AgentSessionOptions, CreateSessionOptions, InMemorySessionRepository, MultiSessionManager,
    PreparedSessionGeneration, RepositorySessionFactory, SessionError, SessionGenerationRequest,
    SessionHeader, SessionRepository,
};
use pi_test_support::{ScriptedProviderPlugin, ScriptedTurn};
use serde_json::{json, value::RawValue};

fn raw_json(value: serde_json::Value) -> Arc<RawValue> {
    Arc::from(serde_json::value::to_raw_value(&value).unwrap())
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct TenantContext {
    tenant: String,
    region: String,
}

const TENANT_METADATA_KEY: &str = "example.tenant";
const WIRE_ROUTING_KEY: &str = "routingKey";

fn env_for_tenant(tenant: &TenantContext) -> Environment {
    Environment::builder()
        .extension(tenant.clone())
        .metadata(TENANT_METADATA_KEY, tenant)
        .unwrap()
        .build()
}

#[derive(Clone)]
struct Probe(Arc<Mutex<Vec<(&'static str, TenantContext)>>>);

#[derive(Clone, Default, serde::Deserialize)]
struct ProbeOptions {
    #[serde(skip)]
    observations: Arc<Mutex<Vec<(&'static str, TenantContext)>>>,
}

#[pi_plugin::plugin]
impl Plugin for Probe {
    type Options = ProbeOptions;
    fn prepare(
        context: &pi_plugin::PrepareContext,
        options: ProbeOptions,
    ) -> Result<Option<Self>, pi_plugin::PrepareError> {
        let tenant = context
            .env()
            .get::<TenantContext>()
            .expect("tenant extension present")
            .clone();
        options
            .observations
            .lock()
            .unwrap()
            .push(("factory", tenant));
        Ok(Some(Self(options.observations)))
    }

    fn id(&self) -> PluginId {
        PluginId::new("environment-probe")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_tool(Arc::new(self.clone()))
    }

    async fn before_agent_start(
        &self,
        context: pi_plugin::AgentPluginContext,
        _: pi_plugin::BeforeAgentStartEvent,
    ) -> Result<pi_plugin::BeforeAgentStartPatch, pi_plugin::PluginError> {
        let tenant = context
            .env()
            .get::<TenantContext>()
            .expect("tenant extension present")
            .clone();
        self.0.lock().unwrap().push(("hook", tenant));
        Ok(Default::default())
    }

    async fn session_start(
        &self,
        context: &pi_plugin::SessionPluginContext,
        _: &pi_plugin::SessionStartEvent,
    ) -> Result<(), pi_plugin::PluginError> {
        let tenant = context
            .env()
            .get::<TenantContext>()
            .expect("tenant extension present")
            .clone();
        self.0.lock().unwrap().push(("session", tenant));
        Ok(())
    }
}

#[async_trait]
impl Tool for Probe {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: "probe".into(),
            label: "probe".into(),
            description: "Observe environment".into(),
            parameters: raw_json(json!({"type":"object"})),
            execution_mode: Default::default(),
            prompt_snippet: None,
            prompt_guidelines: vec![],
        }
    }

    async fn prepare_arguments(
        &self,
        context: &ToolContext,
        input: Arc<RawValue>,
    ) -> Result<Arc<RawValue>, ToolError> {
        let tenant = context
            .env()
            .get::<TenantContext>()
            .expect("tenant extension present")
            .clone();
        self.0.lock().unwrap().push(("prepare", tenant));
        Ok(input)
    }

    async fn execute(
        &self,
        context: ToolContext,
        _: ToolCallId,
        _: Arc<RawValue>,
        _: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        let ext = context
            .env()
            .get::<TenantContext>()
            .expect("tenant extension present");
        let meta: TenantContext = context
            .env()
            .metadata(TENANT_METADATA_KEY)
            .unwrap()
            .expect("tenant metadata present");
        assert_eq!(ext, &meta);
        self.0.lock().unwrap().push(("execute", ext.clone()));
        Ok(ToolResult::text("done"))
    }
}

fn decode_tenant(request: &SessionGenerationRequest) -> TenantContext {
    let raw = request
        .header_metadata
        .as_deref()
        .expect("tenant metadata present");
    let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(raw.get()).unwrap();
    serde_json::from_value(map[TENANT_METADATA_KEY].clone()).unwrap()
}

#[tokio::test]
async fn environment_and_header_extensions_survive_execution_reload_resume_and_fork() {
    let repo = InMemorySessionRepository::new();
    let probe = Probe(Arc::default());
    let recorded = probe.0.clone();
    let fail = Arc::new(AtomicBool::new(false));
    let failure = fail.clone();
    let manager = MultiSessionManager::new(RepositorySessionFactory::new(
        repo.clone(),
        move |request: SessionGenerationRequest| {
            let probe = probe.clone();
            let failure = failure.clone();
            async move {
                if failure.load(Ordering::SeqCst) {
                    return Err(SessionError::Runtime("failed candidate".into()));
                }
                let tenant = decode_tenant(&request);
                let runtime = request
                    .generation_overlay
                    .apply_to(PiRuntime::builder())
                    .env(env_for_tenant(&tenant))
                    .agent_options(AgentOptions {
                        active_tools: vec!["probe".into()],
                        ..Default::default()
                    })
                    .prepare_plugin::<Probe>(ProbeOptions {
                        observations: probe.0,
                    })
                    .provider(ScriptedProviderPlugin::scripted([
                        ScriptedTurn::ToolCalls(vec![ToolCall {
                            id: ToolCallId::new("call"),
                            name: "probe".into(),
                            arguments: raw_json(json!({})),
                            namespace: None,
                            thought_signature: None,
                        }]),
                        ScriptedTurn::Text("complete".into()),
                    ]))
                    .build()?;
                Ok(PreparedSessionGeneration::new(
                    runtime,
                    AgentSessionOptions::default(),
                ))
            }
        },
    ));

    let tenant_a = TenantContext {
        tenant: "acme".into(),
        region: "us-west".into(),
    };
    let tenant_b = TenantContext {
        tenant: "globex".into(),
        region: "eu-central".into(),
    };
    let first = manager
        .create_session(
            CreateSessionOptions::backend_spec(repo.create_backend_spec("env-session").unwrap())
                .session_id("env-session".to_string())
                .metadata_entry(TENANT_METADATA_KEY, &tenant_a)
                .unwrap()
                .metadata_entry("unrelated", &json!({"preserve": true}))
                .unwrap()
                .wire_field(WIRE_ROUTING_KEY, &"shard-a")
                .unwrap()
                .overlay(
                    pi_session::SessionGenerationOverlay::new()
                        .with_execution_origin(pi_plugin::SessionExecutionOrigin::Subagent),
                ),
        )
        .await
        .unwrap();
    let second = manager
        .create_session(
            CreateSessionOptions::backend_spec(repo.create_backend_spec("second").unwrap())
                .metadata_entry(TENANT_METADATA_KEY, &tenant_b)
                .unwrap()
                .wire_field(WIRE_ROUTING_KEY, &"shard-b")
                .unwrap(),
        )
        .await
        .unwrap();

    assert!(!first.current().history().is_materialized());
    assert!(repo.list().unwrap().is_empty());
    assert_eq!(first.id(), "env-session");
    assert_eq!(
        first.current().catalog().execution_origin(),
        pi_plugin::SessionExecutionOrigin::Subagent
    );
    first.reload().await.unwrap();
    assert!(!first.current().history().is_materialized());
    assert!(repo.list().unwrap().is_empty());
    assert_eq!(first.id(), "env-session");

    let first_current = first.current();
    let second_current = second.current();
    let (a, b) = tokio::join!(first_current.prompt("a"), second_current.prompt("b"));
    a.unwrap();
    b.unwrap();
    assert!(first.current().history().is_materialized());

    let persisted_header = repo.read_document("env-session").unwrap().header;
    assert_eq!(
        persisted_header
            .wire_field_as::<String>(WIRE_ROUTING_KEY)
            .unwrap()
            .as_deref(),
        Some("shard-a")
    );
    assert!(persisted_header.wire_field("cwd").is_none());

    fail.store(true, Ordering::SeqCst);
    assert!(first.reload().await.is_err());
    assert_eq!(
        first.current().catalog().env().get::<TenantContext>(),
        Some(&tenant_a)
    );
    fail.store(false, Ordering::SeqCst);

    for stage in ["factory", "hook", "prepare", "execute", "session"] {
        let observed = recorded.lock().unwrap();
        assert!(
            observed
                .iter()
                .any(|(kind, tenant)| *kind == stage && tenant == &tenant_a)
        );
        assert!(
            observed
                .iter()
                .any(|(kind, tenant)| *kind == stage && tenant == &tenant_b)
        );
    }

    let fork_point = first.current().history().leaf_id().unwrap();
    first
        .fork_session(fork_point, pi_session::ForkPosition::At)
        .await
        .unwrap();
    let fork_header = first.current().history().header();
    assert_eq!(
        fork_header
            .wire_field_as::<String>(WIRE_ROUTING_KEY)
            .unwrap()
            .as_deref(),
        Some("shard-a")
    );
    let fork_metadata: serde_json::Value =
        serde_json::from_str(fork_header.metadata.as_ref().unwrap().get()).unwrap();
    assert_eq!(fork_metadata["unrelated"], json!({"preserve": true}));

    first.resume_session("env-session").await.unwrap();
    assert_eq!(
        first.current().catalog().env().get::<TenantContext>(),
        Some(&tenant_a)
    );
    manager.shutdown().await.unwrap();
}

#[test]
fn session_header_round_trips_unknown_wire_fields_and_rejects_reserved_keys() {
    let mut header = SessionHeader::new("session-1");
    assert!(header.extra.is_empty());
    assert!(
        header
            .set_wire_field_value("id", Some(&"overwrite"))
            .is_err()
    );
    assert!(
        header
            .set_wire_field_value("version", Some(&99u32))
            .is_err()
    );
    header
        .set_wire_field_value("cwd", Some(&"/app/project"))
        .unwrap();
    header
        .set_wire_field_value("customTag", Some(&42u64))
        .unwrap();

    let encoded = serde_json::to_string(&header).unwrap();
    let raw: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(raw["cwd"], json!("/app/project"));
    assert_eq!(raw["customTag"], json!(42));

    let decoded: SessionHeader = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, header);
    assert_eq!(
        decoded.wire_field_as::<String>("cwd").unwrap().as_deref(),
        Some("/app/project")
    );
    assert_eq!(decoded.wire_field_as::<u64>("customTag").unwrap(), Some(42));

    // A pure SDK header with no wire extensions omits `cwd` completely.
    let pure = SessionHeader::new("pure-sdk");
    let pure_json: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&pure).unwrap()).unwrap();
    assert!(pure_json.get("cwd").is_none());
}

#[tokio::test]
async fn replace_session_and_new_session_preserve_or_replace_metadata_and_wire_fields() {
    let repo = InMemorySessionRepository::new();
    let observed_metadata: Arc<Mutex<Vec<Option<serde_json::Value>>>> =
        Arc::new(Mutex::new(Vec::new()));
    let observed_clone = Arc::clone(&observed_metadata);

    let manager = MultiSessionManager::new(RepositorySessionFactory::new(
        repo.clone(),
        move |request: SessionGenerationRequest| {
            let observed = Arc::clone(&observed_clone);
            async move {
                let parsed = request
                    .header_metadata
                    .as_deref()
                    .map(|raw| serde_json::from_str::<serde_json::Value>(raw.get()).unwrap());
                observed.lock().unwrap().push(parsed);
                let tenant = decode_tenant(&request);
                let runtime = PiRuntime::builder()
                    .env(env_for_tenant(&tenant))
                    .provider(ScriptedProviderPlugin::scripted([ScriptedTurn::Text(
                        "ok".into(),
                    )]))
                    .build()?;
                Ok(PreparedSessionGeneration::new(
                    runtime,
                    AgentSessionOptions::default(),
                ))
            }
        },
    ));

    let tenant_a = TenantContext {
        tenant: "a".into(),
        region: "us".into(),
    };
    let tenant_b = TenantContext {
        tenant: "b".into(),
        region: "eu".into(),
    };

    let session = manager
        .create_session(
            CreateSessionOptions::backend_spec(repo.create_backend_spec("a").unwrap())
                .metadata_entry(TENANT_METADATA_KEY, &tenant_a)
                .unwrap()
                .metadata_entry("oldOnly", &true)
                .unwrap()
                .wire_field(WIRE_ROUTING_KEY, &"shard-a")
                .unwrap(),
        )
        .await
        .unwrap();

    // Default allocate_new_session merges requested metadata and keeps wire fields.
    let mut overlay = serde_json::Map::new();
    overlay.insert("extraFlag".into(), json!("kept"));
    session
        .new_session(NewSessionOptions {
            parent_session: None,
            metadata: Some(overlay),
        })
        .await
        .unwrap();
    let merged_header = session.current().history().header();
    assert_eq!(
        merged_header
            .wire_field_as::<String>(WIRE_ROUTING_KEY)
            .unwrap()
            .as_deref(),
        Some("shard-a")
    );
    let merged_meta: serde_json::Value =
        serde_json::from_str(merged_header.metadata.as_ref().unwrap().get()).unwrap();
    assert_eq!(merged_meta["oldOnly"], json!(true));
    assert_eq!(merged_meta["extraFlag"], json!("kept"));

    // replace_session swaps metadata and wire fields cleanly without leaking old keys.
    session
        .replace_session(
            CreateSessionOptions::backend_spec(repo.create_backend_spec("b").unwrap())
                .metadata_entry(TENANT_METADATA_KEY, &tenant_b)
                .unwrap()
                .wire_field(WIRE_ROUTING_KEY, &"shard-b")
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        session.current().catalog().env().get::<TenantContext>(),
        Some(&tenant_b)
    );
    session.current().prompt("hello b").await.unwrap();
    assert!(session.current().history().is_materialized());

    let reopened = repo.open("b").unwrap();
    assert_eq!(
        reopened
            .header()
            .wire_field_as::<String>(WIRE_ROUTING_KEY)
            .unwrap()
            .as_deref(),
        Some("shard-b")
    );
    let reopened_meta: serde_json::Value =
        serde_json::from_str(reopened.header().metadata.as_ref().unwrap().get()).unwrap();
    assert!(reopened_meta.get("oldOnly").is_none());
    assert!(reopened_meta.get("extraFlag").is_none());

    assert_eq!(observed_metadata.lock().unwrap().len(), 3);
    manager.shutdown().await.unwrap();
}
