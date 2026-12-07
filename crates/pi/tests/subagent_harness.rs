use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pi::{AgentHarness, CreateSessionOptions, ModelSelection, SubagentProfile, SubagentRuntime};
use pi_core::{ModelSpec, PluginId, ToolCall, ToolCallId, ToolResult};
use pi_plugin::{ProviderPlugin, ProviderRegisterContext};
use pi_plugin_subagents::SubagentsPlugin;
use pi_runtime::PiRuntime;
use pi_test_support::{ScriptedProviderPlugin, ScriptedTurn, raw_json_value};
use serde_json::{Value, json};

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

fn tool_details(result: &ToolResult) -> Value {
    result
        .details
        .as_deref()
        .map(|raw| serde_json::from_str(raw.get()).unwrap())
        .unwrap_or(Value::Null)
}

#[tokio::test]
async fn generic_sdk_harness_supports_subagents_without_custom_session_registered() {
    let repo = pi::InMemorySessionRepository::new();
    let subagents = SubagentRuntime::default();
    let profile = SubagentProfile::new("reviewer", "Reviewer", "Ping parent");
    let generation_index = Arc::new(AtomicUsize::new(0));
    let harness = AgentHarness::builder(
        ModelSelection::new("scripted", "test"),
        "SDK orchestrator prompt",
    )
    .session_repository(repo.clone())
    .provider_factory({
        let generation_index = Arc::clone(&generation_index);
        move || {
            if generation_index.fetch_add(1, Ordering::SeqCst) == 0 {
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
    .provider_factory(|| TestModelCatalogPlugin)
    .try_plugin({
        let subagents = subagents.clone();
        let profile = profile.clone();
        move || SubagentsPlugin::from_profiles(subagents.clone(), [profile.clone()])
    })
    .build();

    let root_spec = pi::SessionRepository::create_backend_spec(&repo, "sdk-root").unwrap();
    let parent_key = root_spec.storage_key().unwrap().to_string();
    let root = harness
        .sessions()
        .create_session(CreateSessionOptions::backend_spec(root_spec))
        .await
        .unwrap();
    root.current().prompt("seed sdk parent").await.unwrap();

    let probe_runtime = PiRuntime::builder()
        .plugin(SubagentsPlugin::from_profiles(subagents.clone(), [profile.clone()]).unwrap())
        .build()
        .unwrap();
    let agent_runtime = probe_runtime.agent().runtime();
    let probe_reg = agent_runtime.registries();
    let spawn_tool = probe_reg.tool("spawn_agent").unwrap().clone();
    let wait_tool = probe_reg.tool("wait_agent").unwrap().clone();
    let context = pi_plugin::ToolContext::with_plugin_context(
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
    .session_repository(repo.clone())
    .provider_factory(|| {
        ScriptedProviderPlugin::scripted([ScriptedTurn::Text("sdk turn two done".into())])
    })
    .provider_factory(|| TestModelCatalogPlugin)
    .try_plugin({
        let subagents = subagents.clone();
        let profile = profile.clone();
        move || SubagentsPlugin::from_profiles(subagents.clone(), [profile.clone()])
    })
    .build();
    let reopened = harness
        .sessions()
        .open_session(&parent_key, Default::default())
        .await
        .unwrap();
    let probe_runtime = PiRuntime::builder()
        .plugin(SubagentsPlugin::from_profiles(subagents.clone(), [profile]).unwrap())
        .build()
        .unwrap();
    let agent_runtime = probe_runtime.agent().runtime();
    let probe_reg = agent_runtime.registries();
    let followup_tool = probe_reg.tool("followup_task").unwrap().clone();
    let wait_tool = probe_reg.tool("wait_agent").unwrap().clone();
    let context = pi_plugin::ToolContext::with_plugin_context(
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
