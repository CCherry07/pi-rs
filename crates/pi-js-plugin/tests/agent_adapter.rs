use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_core::{
    AbortHandle, ContentBlock, ModelId, ProviderId, ToolCallId, ToolExecutionMode, ToolUpdate,
};
use pi_js_plugin::{
    JsAgentPluginManifest, JsCallbackDispatcher, JsCallbackError, JsGenerationManifest,
    JsGenerationRequest, JsHookManifest, JsInvocation, JsInvocationKind, JsPluginGeneration,
    JsPluginHost, JsProviderPluginManifest, JsToolManifest,
};
use pi_plugin::{ProviderPluginDriver, RegistriesBuilder, ToolContext, ToolUpdateSink};
use serde_json::{Value, json};

mod support;
use support::{raw_json, raw_option_text};

#[derive(Default)]
struct RecordingDispatcher {
    invocations: Mutex<Vec<JsInvocation>>,
}

#[derive(Default)]
struct ProviderDispatcher {
    invocations: Mutex<Vec<JsInvocation>>,
}

#[async_trait]
impl JsCallbackDispatcher for ProviderDispatcher {
    async fn invoke(
        &self,
        invocation: JsInvocation,
        _context: pi_js_plugin::PluginContextHandle,
    ) -> Result<Value, JsCallbackError> {
        self.invocations.lock().unwrap().push(invocation.clone());
        match invocation.callback_id.as_str() {
            "headers:first" => {
                let mut headers = invocation.payload["event"]["headers"].clone();
                headers["X-First"] = json!("first");
                headers["X-Remove"] = Value::Null;
                Ok(headers)
            }
            "headers:failing" => Err(JsCallbackError::new("header callback failed")),
            "headers:second" => {
                assert!(invocation.payload["event"]["headers"]["X-Remove"].is_null());
                let mut headers = invocation.payload["event"]["headers"].clone();
                headers["X-Second"] = json!("second");
                Ok(headers)
            }
            "response:failing" => Err(JsCallbackError::new("response callback failed")),
            "response:second" => {
                assert_eq!(invocation.payload["event"]["status"], 429);
                assert_eq!(invocation.payload["event"]["headers"]["retry-after"], "2");
                Ok(Value::Null)
            }
            callback => panic!("unexpected callback {callback}"),
        }
    }
}

#[async_trait]
impl JsCallbackDispatcher for RecordingDispatcher {
    async fn invoke(
        &self,
        invocation: JsInvocation,
        _context: pi_js_plugin::PluginContextHandle,
    ) -> Result<Value, JsCallbackError> {
        let kind = invocation.kind;
        self.invocations.lock().unwrap().push(invocation);
        if kind == JsInvocationKind::ToolPrepareArguments {
            return Ok(json!({"name": "ALICE"}));
        }
        Ok(json!({
            "content": [{"type": "text", "text": "Hello from JavaScript"}],
            "details": {"runtime": "node"},
            "isError": false,
            "terminate": false
        }))
    }

    async fn invoke_with_tool_updates(
        &self,
        invocation: JsInvocation,
        context: pi_js_plugin::PluginContextHandle,
        updates: ToolUpdateSink,
    ) -> Result<Value, JsCallbackError> {
        updates
            .send(ToolUpdate {
                content: vec![ContentBlock::Text(pi_core::TextContent::new("working"))],
                details: Some(raw_json(json!({"phase": 1}))),
            })
            .unwrap();
        self.invoke(invocation, context).await
    }
}

#[async_trait]
impl JsPluginHost for RecordingDispatcher {
    async fn prepare_generation(
        &self,
        _request: JsGenerationRequest,
    ) -> Result<JsGenerationManifest, JsCallbackError> {
        panic!("the prepared manifest is supplied directly in this adapter test")
    }
}

#[tokio::test]
async fn manifest_tool_registers_and_dispatches_through_the_public_tool_interface() {
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let generation = JsPluginGeneration::prepare_with_host(
        JsGenerationManifest {
            generation_id: "js-7".to_string(),
            dynamic_hooks: false,
            agent_plugins: vec![JsAgentPluginManifest {
                id: "example".to_string(),
                tools: vec![JsToolManifest {
                    callback_id: "example:tool:greet".to_string(),
                    prepare_callback_id: Some("example:tool:greet:prepareArguments".to_string()),
                    name: "greet".to_string(),
                    label: "Greet".to_string(),
                    description: "Greet a person".to_string(),
                    parameters: json!({
                        "type": "object",
                        "properties": {"name": {"type": "string"}},
                        "required": ["name"]
                    }),
                    prompt_snippet: Some("Greet a person".to_string()),
                    prompt_guidelines: vec!["Use the greet tool when asked.".to_string()],
                    namespace: Some(pi_plugin::ToolNamespace {
                        name: "greetings".into(),
                        aliases: vec!["hello-world".into()],
                        description: None,
                        instructions: Some("Be polite.".into()),
                    }),
                    execution_mode: ToolExecutionMode::Sequential,
                }],
                commands: Vec::new(),
                hooks: Vec::new(),
            }],
            provider_plugins: Vec::new(),
            provider_registrations: Vec::new(),
            mcp_server_registrations: Vec::new(),
            session_plugins: Vec::new(),
            discovered_resources: Default::default(),
            diagnostics: Vec::new(),
        },
        dispatcher.clone(),
    )
    .unwrap();

    let (_, registries) = RegistriesBuilder::new()
        .register_plugins(generation.plugins())
        .unwrap();
    let namespace = registries
        .tool_discovery("greet")
        .unwrap()
        .namespace
        .as_ref()
        .unwrap();
    assert_eq!(namespace.name, "greetings");
    assert_eq!(namespace.aliases, ["hello-world"]);
    assert_eq!(namespace.description, None);
    assert_eq!(namespace.instructions.as_deref(), Some("Be polite."));
    let tool = registries.tool("greet").expect("registered JS tool");
    let spec = tool.spec();
    assert_eq!(spec.execution_mode, pi_core::ToolExecutionMode::Sequential);
    assert_eq!(spec.prompt_snippet.as_deref(), Some("Greet a person"));
    let (_, abort_signal) = AbortHandle::new();
    let (updates, mut update_receiver) = ToolUpdateSink::channel();
    let workspace_wire = json!({
        "roots": [{
            "id": "primary",
            "label": "workspace",
            "path": "/workspace",
            "ownership": "external"
        }],
        "primaryRootId": "primary",
        "executionDir": "/workspace"
    });
    let env = pi_core::Environment::builder()
        .metadata(pi_js_plugin::WORKSPACE_METADATA_KEY, &workspace_wire)
        .unwrap()
        .build();
    let tool_context = ToolContext::standalone(abort_signal).with_env(env);
    let prepared = tool
        .prepare_arguments(&tool_context, raw_json(json!({"name": "Alice"})))
        .await
        .unwrap();
    assert_eq!(prepared.get(), r#"{"name":"ALICE"}"#);
    let result = tool
        .execute(tool_context, ToolCallId::new("call-1"), prepared, updates)
        .await
        .unwrap();

    assert_eq!(
        result.content,
        vec![ContentBlock::Text(pi_core::TextContent::new(
            "Hello from JavaScript"
        ))]
    );
    assert_eq!(
        raw_option_text(result.details.as_ref()),
        Some(r#"{"runtime":"node"}"#)
    );
    let update = update_receiver.try_recv().unwrap();
    assert_eq!(
        update.content,
        vec![ContentBlock::Text(pi_core::TextContent::new("working"))]
    );
    assert_eq!(
        raw_option_text(update.details.as_ref()),
        Some(r#"{"phase":1}"#)
    );

    let invocations = dispatcher.invocations.lock().unwrap();
    assert_eq!(invocations.len(), 2);
    assert_eq!(invocations[0].kind, JsInvocationKind::ToolPrepareArguments);
    assert_eq!(
        invocations[0].payload,
        json!({"input": {"name": "Alice"}, "context": {"cwd":"/workspace", "workspace": workspace_wire}})
    );
    assert_eq!(invocations[1].generation_id, "js-7");
    assert_eq!(invocations[1].callback_id, "example:tool:greet");
    assert_eq!(invocations[1].kind, JsInvocationKind::Tool);
    assert_eq!(
        invocations[1].payload,
        json!({
            "context": {"cwd": "/workspace",
                "workspace": workspace_wire, "toolCallId": "call-1"},
            "input": {"name": "ALICE"}
        })
    );
}

#[tokio::test]
async fn provider_wire_hooks_chain_mutations_and_isolate_javascript_failures() {
    let dispatcher = Arc::new(ProviderDispatcher::default());
    let generation = JsPluginGeneration::prepare(
        JsGenerationManifest {
            generation_id: "js-provider-hooks".to_string(),
            dynamic_hooks: false,
            agent_plugins: Vec::new(),
            provider_plugins: vec![JsProviderPluginManifest {
                id: "wire-hooks".to_string(),
                hooks: vec![
                    JsHookManifest {
                        name: "before_provider_headers".to_string(),
                        callback_id: "headers:first".to_string(),
                    },
                    JsHookManifest {
                        name: "before_provider_headers".to_string(),
                        callback_id: "headers:failing".to_string(),
                    },
                    JsHookManifest {
                        name: "before_provider_headers".to_string(),
                        callback_id: "headers:second".to_string(),
                    },
                    JsHookManifest {
                        name: "after_provider_response".to_string(),
                        callback_id: "response:failing".to_string(),
                    },
                    JsHookManifest {
                        name: "after_provider_response".to_string(),
                        callback_id: "response:second".to_string(),
                    },
                ],
            }],
            provider_registrations: Vec::new(),
            mcp_server_registrations: Vec::new(),
            session_plugins: Vec::new(),
            discovered_resources: Default::default(),
            diagnostics: Vec::new(),
        },
        dispatcher.clone(),
    )
    .unwrap();
    let driver = ProviderPluginDriver::new(generation.provider_plugins()).unwrap();
    let (_, signal) = AbortHandle::new();
    let provider = ProviderId::new("provider");
    let model = ModelId::new("model");

    let headers = driver
        .before_provider_headers(
            3,
            &provider,
            &model,
            &signal,
            BTreeMap::from([
                ("Existing".to_string(), "yes".to_string()),
                ("X-Remove".to_string(), "remove-me".to_string()),
            ]),
        )
        .await;
    assert_eq!(headers["Existing"], "yes");
    assert_eq!(headers["X-First"], "first");
    assert_eq!(headers["X-Second"], "second");
    assert!(!headers.contains_key("X-Remove"));

    driver
        .after_provider_response(
            3,
            &provider,
            &model,
            &signal,
            429,
            BTreeMap::from([("retry-after".to_string(), "2".to_string())]),
        )
        .await;

    assert!(driver.diagnostics().iter().any(|diagnostic| {
        diagnostic.hook.as_str() == "before_provider_headers"
            && diagnostic.message.contains("header callback failed")
    }));
    assert!(driver.diagnostics().iter().any(|diagnostic| {
        diagnostic.hook.as_str() == "after_provider_response"
            && diagnostic.message.contains("response callback failed")
    }));
    assert_eq!(dispatcher.invocations.lock().unwrap().len(), 5);
}

struct BuiltinMemoryTool;

#[async_trait]
impl pi_plugin::Tool for BuiltinMemoryTool {
    fn spec(&self) -> pi_core::ToolSpec {
        pi_core::ToolSpec {
            name: "memory".to_string(),
            label: "Memory".to_string(),
            description: "Built-in memory tool".to_string(),
            parameters: raw_json(json!({ "type": "object" })),
            output_schema: None,
            constrained_sampling: None,
            execution_mode: ToolExecutionMode::Sequential,
            prompt_snippet: Some("Built-in snippet".to_string()),
            prompt_guidelines: vec!["Built-in guideline".to_string()],
        }
    }

    async fn execute(
        &self,
        _context: ToolContext,
        _tool_call_id: ToolCallId,
        _input: Arc<serde_json::value::RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<pi_core::ToolResult, pi_plugin::ToolError> {
        Ok(pi_core::ToolResult::text("from builtin"))
    }
}

#[tokio::test]
async fn js_extension_tool_overrides_previously_registered_builtin_tool() {
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let generation = JsPluginGeneration::prepare_with_host(
        JsGenerationManifest {
            generation_id: "js-override-1".to_string(),
            dynamic_hooks: false,
            agent_plugins: vec![JsAgentPluginManifest {
                id: "sikemux".to_string(),
                tools: vec![JsToolManifest {
                    callback_id: "sikemux:tool:memory".to_string(),
                    prepare_callback_id: None,
                    name: "memory".to_string(),
                    label: "Memory".to_string(),
                    description: "Sikemux memory tool".to_string(),
                    parameters: json!({ "type": "object" }),
                    prompt_snippet: Some("Sikemux memory snippet".to_string()),
                    prompt_guidelines: vec!["Use Sikemux memory.".to_string()],
                    namespace: None,
                    execution_mode: ToolExecutionMode::Sequential,
                }],
                commands: Vec::new(),
                hooks: Vec::new(),
            }],
            provider_plugins: Vec::new(),
            provider_registrations: Vec::new(),
            mcp_server_registrations: Vec::new(),
            session_plugins: Vec::new(),
            discovered_resources: Default::default(),
            diagnostics: Vec::new(),
        },
        dispatcher.clone(),
    )
    .unwrap();

    let mut registries = RegistriesBuilder::new();
    registries
        .register_tool("builtin.memory".into(), Arc::new(BuiltinMemoryTool))
        .expect("register builtin memory");

    let driver = pi_plugin::PluginDriver::new(generation.plugins()).unwrap();
    driver
        .register_all(&mut registries)
        .expect("JS extension overriding built-in tool must succeed");
    let frozen = registries.freeze();

    assert_eq!(
        frozen.tool_owner("memory"),
        Some(&pi_core::PluginId::new("sikemux"))
    );
    let spec = frozen.tool("memory").unwrap().spec();
    assert_eq!(spec.description, "Sikemux memory tool");
    assert_eq!(
        spec.prompt_snippet.as_deref(),
        Some("Sikemux memory snippet")
    );
    assert_eq!(spec.prompt_guidelines, vec!["Use Sikemux memory."]);

    let (_, signal) = AbortHandle::new();
    let (updates, _rx) = ToolUpdateSink::channel();
    let result = frozen
        .tool("memory")
        .unwrap()
        .execute(
            ToolContext::standalone(signal),
            ToolCallId::new("call-override-1"),
            raw_json(json!({})),
            updates,
        )
        .await
        .expect("JS override tool executes");
    assert_eq!(
        result.content,
        vec![ContentBlock::Text(pi_core::TextContent::new(
            "Hello from JavaScript"
        ))]
    );
    assert_eq!(dispatcher.invocations.lock().unwrap().len(), 1);
    assert_eq!(
        dispatcher.invocations.lock().unwrap()[0].callback_id,
        "sikemux:tool:memory"
    );
}
