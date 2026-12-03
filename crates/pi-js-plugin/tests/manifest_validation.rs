use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_js_plugin::{
    JsAgentPluginManifest, JsCallbackDispatcher, JsCallbackError, JsGenerationManifest,
    JsHookManifest, JsInvocation, JsMcpServerRegistration, JsPluginGeneration,
    JsProviderPluginManifest, JsProviderRegistration,
};
use pi_plugin::AgentHook;
use serde_json::Value;

#[derive(Default)]
struct RetiringDispatcher {
    retired: Mutex<Vec<String>>,
}

#[test]
fn legacy_callback_lists_merge_without_reordering_either_hook_family() {
    let manifest = |session_ids: &[&str]| JsGenerationManifest {
        generation_id: "ordered".into(),
        dynamic_hooks: false,
        agent_plugins: ["shared", "agent-only"]
            .map(|id| JsAgentPluginManifest {
                id: id.into(),
                tools: Vec::new(),
                commands: Vec::new(),
                hooks: Vec::new(),
            })
            .to_vec(),
        session_plugins: session_ids
            .iter()
            .map(|id| pi_js_plugin::JsSessionPluginManifest {
                id: (*id).into(),
                hooks: Vec::new(),
            })
            .collect(),
        provider_plugins: Vec::new(),
        provider_registrations: Vec::new(),
        mcp_server_registrations: Vec::new(),
        discovered_resources: Default::default(),
        diagnostics: Vec::new(),
    };
    let generation = JsPluginGeneration::prepare(
        manifest(&["session-only", "shared"]),
        Arc::new(RetiringDispatcher::default()),
    )
    .unwrap();
    assert_eq!(
        generation
            .plugins()
            .iter()
            .map(|plugin| plugin.id().to_string())
            .collect::<Vec<_>>(),
        ["session-only", "shared", "agent-only"]
    );
    assert!(
        JsPluginGeneration::prepare(
            manifest(&["agent-only", "shared"]),
            Arc::new(RetiringDispatcher::default()),
        )
        .is_err()
    );
}

#[test]
fn configured_provider_registrations_are_validated_and_retained() {
    let dispatcher = Arc::new(RetiringDispatcher::default());
    let generation = JsPluginGeneration::prepare(
        JsGenerationManifest {
            generation_id: "js-provider-registration".to_string(),
            dynamic_hooks: false,
            agent_plugins: Vec::new(),
            provider_plugins: Vec::new(),
            provider_registrations: vec![JsProviderRegistration {
                plugin_id: "js:0:provider.ts".to_string(),
                path: "/provider.ts".to_string(),
                name: "proxy".to_string(),
                config: serde_json::json!({"baseUrl": "https://proxy.example/v1"}),
                stream_simple_callback_id: None,
                refresh_models_callback_id: None,
                oauth: None,
            }],
            mcp_server_registrations: Vec::new(),
            session_plugins: Vec::new(),
            discovered_resources: Default::default(),
            diagnostics: Vec::new(),
        },
        dispatcher,
    )
    .unwrap();

    assert_eq!(generation.provider_registrations()[0].name, "proxy");
}

#[test]
fn configured_mcp_server_registrations_are_validated_and_retained() {
    let generation = JsPluginGeneration::prepare(
        JsGenerationManifest {
            generation_id: "js-mcp-registration".to_string(),
            dynamic_hooks: false,
            agent_plugins: vec![JsAgentPluginManifest {
                id: "js:0:mcp.ts".to_string(),
                tools: Vec::new(),
                commands: Vec::new(),
                hooks: Vec::new(),
            }],
            provider_plugins: Vec::new(),
            provider_registrations: Vec::new(),
            mcp_server_registrations: vec![JsMcpServerRegistration {
                plugin_id: "js:0:mcp.ts".to_string(),
                path: "/mcp.ts".to_string(),
                name: "docs".to_string(),
                config: serde_json::json!({
                    "url": "https://example.com/mcp",
                    "headers": {"Authorization": "secret-token"}
                }),
            }],
            session_plugins: Vec::new(),
            discovered_resources: Default::default(),
            diagnostics: Vec::new(),
        },
        Arc::new(RetiringDispatcher::default()),
    )
    .unwrap();

    assert_eq!(generation.mcp_server_registrations()[0].name, "docs");
    let debug = format!("{:?}", generation.mcp_server_registrations()[0]);
    assert!(!debug.contains("secret-token"), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");
}

#[test]
fn mcp_server_registration_requires_a_manifest_plugin_owner() {
    let dispatcher = Arc::new(RetiringDispatcher::default());
    let result = JsPluginGeneration::prepare(
        JsGenerationManifest {
            generation_id: "js-orphan-mcp-registration".to_string(),
            dynamic_hooks: false,
            agent_plugins: Vec::new(),
            provider_plugins: Vec::new(),
            provider_registrations: Vec::new(),
            mcp_server_registrations: vec![JsMcpServerRegistration {
                plugin_id: "missing-owner".to_string(),
                path: "/mcp.ts".to_string(),
                name: "docs".to_string(),
                config: serde_json::json!({"command":"fixture"}),
            }],
            session_plugins: Vec::new(),
            discovered_resources: Default::default(),
            diagnostics: Vec::new(),
        },
        dispatcher.clone(),
    );

    let error = result.err().expect("orphan MCP registration was accepted");
    assert!(error.to_string().contains("no matching agent plugin owner"));
    assert_eq!(
        *dispatcher.retired.lock().unwrap(),
        ["js-orphan-mcp-registration"]
    );
}

#[test]
fn malformed_provider_registration_retires_the_candidate_generation() {
    let dispatcher = Arc::new(RetiringDispatcher::default());
    let result = JsPluginGeneration::prepare(
        JsGenerationManifest {
            generation_id: "js-invalid-provider-registration".to_string(),
            dynamic_hooks: false,
            agent_plugins: Vec::new(),
            provider_plugins: Vec::new(),
            provider_registrations: vec![JsProviderRegistration {
                plugin_id: "js:0:provider.ts".to_string(),
                path: "/provider.ts".to_string(),
                name: "proxy".to_string(),
                config: serde_json::json!("not-an-object"),
                stream_simple_callback_id: None,
                refresh_models_callback_id: None,
                oauth: None,
            }],
            mcp_server_registrations: Vec::new(),
            session_plugins: Vec::new(),
            discovered_resources: Default::default(),
            diagnostics: Vec::new(),
        },
        dispatcher.clone(),
    );

    let error = match result {
        Ok(_) => panic!("malformed provider registration was accepted"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("config must be an object"));
    assert_eq!(
        *dispatcher.retired.lock().unwrap(),
        ["js-invalid-provider-registration"]
    );
}

#[async_trait]
impl JsCallbackDispatcher for RetiringDispatcher {
    async fn invoke(
        &self,
        _invocation: JsInvocation,
        _context: pi_js_plugin::PluginContextHandle,
    ) -> Result<Value, JsCallbackError> {
        unreachable!("manifest validation does not invoke callbacks")
    }

    fn retire_generation(&self, generation_id: &str) {
        self.retired.lock().unwrap().push(generation_id.to_string());
    }
}

fn empty_agent(hooks: Vec<JsHookManifest>) -> JsAgentPluginManifest {
    JsAgentPluginManifest {
        id: "extension".to_string(),
        tools: Vec::new(),
        commands: Vec::new(),
        hooks,
    }
}

#[test]
fn agent_hook_interests_are_derived_from_the_validated_manifest() {
    let dispatcher = Arc::new(RetiringDispatcher::default());
    let generation = JsPluginGeneration::prepare(
        JsGenerationManifest {
            generation_id: "js-interests".to_string(),
            dynamic_hooks: false,
            agent_plugins: vec![empty_agent(vec![JsHookManifest {
                name: "input".to_string(),
                callback_id: "input-callback".to_string(),
            }])],
            provider_plugins: Vec::new(),
            provider_registrations: Vec::new(),
            mcp_server_registrations: Vec::new(),
            session_plugins: Vec::new(),
            discovered_resources: Default::default(),
            diagnostics: Vec::new(),
        },
        dispatcher,
    )
    .unwrap();

    let plugin = generation.plugins().remove(0);
    let interests = plugin.hook_interests();
    assert!(interests.contains(AgentHook::Input));
    assert!(!interests.contains(AgentHook::Context));
}

#[test]
fn observer_batching_keeps_mutating_hooks_on_their_owning_plugin() {
    let dispatcher = Arc::new(RetiringDispatcher::default());
    let generation = JsPluginGeneration::prepare(
        JsGenerationManifest {
            generation_id: "js-observer-routes".to_string(),
            dynamic_hooks: false,
            agent_plugins: vec![
                JsAgentPluginManifest {
                    id: "first".to_string(),
                    tools: Vec::new(),
                    commands: Vec::new(),
                    hooks: Vec::new(),
                },
                JsAgentPluginManifest {
                    id: "second".to_string(),
                    tools: Vec::new(),
                    commands: Vec::new(),
                    hooks: vec![
                        JsHookManifest {
                            name: "message_update".to_string(),
                            callback_id: "message-update".to_string(),
                        },
                        JsHookManifest {
                            name: "tool_call".to_string(),
                            callback_id: "tool-call".to_string(),
                        },
                    ],
                },
            ],
            provider_plugins: Vec::new(),
            provider_registrations: Vec::new(),
            mcp_server_registrations: Vec::new(),
            session_plugins: Vec::new(),
            discovered_resources: Default::default(),
            diagnostics: Vec::new(),
        },
        dispatcher,
    )
    .unwrap();

    let plugins = generation.plugins();
    assert_eq!(plugins[0].id().as_str(), "first");
    assert!(
        plugins[0]
            .hook_interests()
            .contains(AgentHook::MessageUpdate)
    );
    assert!(!plugins[0].hook_interests().contains(AgentHook::ToolCall));
    assert_eq!(plugins[1].id().as_str(), "second");
    assert!(plugins[1].hook_interests().contains(AgentHook::ToolCall));
    assert!(
        !plugins[1]
            .hook_interests()
            .contains(AgentHook::MessageUpdate)
    );
}

#[test]
fn unsupported_hooks_fail_the_candidate_and_retire_its_host_generation() {
    let dispatcher = Arc::new(RetiringDispatcher::default());
    let result = JsPluginGeneration::prepare(
        JsGenerationManifest {
            generation_id: "js-invalid".to_string(),
            dynamic_hooks: false,
            agent_plugins: vec![empty_agent(vec![JsHookManifest {
                name: "model_select".to_string(),
                callback_id: "model-select".to_string(),
            }])],
            provider_plugins: Vec::new(),
            provider_registrations: Vec::new(),
            mcp_server_registrations: Vec::new(),
            session_plugins: Vec::new(),
            discovered_resources: Default::default(),
            diagnostics: Vec::new(),
        },
        dispatcher.clone(),
    );

    let error = match result {
        Ok(_) => panic!("unsupported hook was accepted"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("unsupported agent hook"));
    assert_eq!(*dispatcher.retired.lock().unwrap(), ["js-invalid"]);
}

#[test]
fn callback_ids_are_unique_across_the_three_lifecycle_manifests() {
    let dispatcher = Arc::new(RetiringDispatcher::default());
    let result = JsPluginGeneration::prepare(
        JsGenerationManifest {
            generation_id: "js-duplicate".to_string(),
            dynamic_hooks: false,
            agent_plugins: vec![empty_agent(vec![JsHookManifest {
                name: "input".to_string(),
                callback_id: "same-callback".to_string(),
            }])],
            provider_plugins: vec![JsProviderPluginManifest {
                id: "extension".to_string(),
                hooks: vec![JsHookManifest {
                    name: "before_provider_request".to_string(),
                    callback_id: "same-callback".to_string(),
                }],
            }],
            provider_registrations: Vec::new(),
            mcp_server_registrations: Vec::new(),
            session_plugins: Vec::new(),
            discovered_resources: Default::default(),
            diagnostics: Vec::new(),
        },
        dispatcher,
    );

    let error = match result {
        Ok(_) => panic!("duplicate callback was accepted"),
        Err(error) => error,
    };
    assert!(
        error
            .to_string()
            .contains("duplicate callback id: same-callback")
    );
}

#[test]
fn empty_provider_callback_id_retires_candidate_generation() {
    let dispatcher = Arc::new(RetiringDispatcher::default());
    let result = JsPluginGeneration::prepare(
        JsGenerationManifest {
            generation_id: "js-empty-provider-cb".to_string(),
            dynamic_hooks: false,
            agent_plugins: Vec::new(),
            provider_plugins: Vec::new(),
            provider_registrations: vec![JsProviderRegistration {
                plugin_id: "js:0:provider.ts".to_string(),
                path: "/provider.ts".to_string(),
                name: "custom".to_string(),
                config: serde_json::json!({}),
                stream_simple_callback_id: Some("   ".to_string()),
                refresh_models_callback_id: None,
                oauth: None,
            }],
            mcp_server_registrations: Vec::new(),
            session_plugins: Vec::new(),
            discovered_resources: Default::default(),
            diagnostics: Vec::new(),
        },
        dispatcher.clone(),
    );

    let error = match result {
        Ok(_) => panic!("empty callback id was accepted"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("callback id must not be empty"));
    assert_eq!(
        *dispatcher.retired.lock().unwrap(),
        ["js-empty-provider-cb"]
    );
}
