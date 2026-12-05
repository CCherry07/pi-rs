//! Manifest, wire request/response, and invocation payload types for JS extensions.

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use pi_core::{AssistantMessage, Message, StreamEvent, ToolExecutionMode};
use pi_plugin::PresentationMode;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::JsPluginError;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsGenerationManifest {
    pub generation_id: String,
    #[serde(default)]
    pub dynamic_hooks: bool,
    #[serde(default)]
    pub agent_plugins: Vec<JsAgentPluginManifest>,
    #[serde(default)]
    pub provider_plugins: Vec<JsProviderPluginManifest>,
    #[serde(default)]
    pub provider_registrations: Vec<JsProviderRegistration>,
    #[serde(default)]
    pub mcp_server_registrations: Vec<JsMcpServerRegistration>,
    #[serde(default)]
    pub session_plugins: Vec<JsSessionPluginManifest>,
    #[serde(default)]
    pub discovered_resources: JsDiscoveredResources,
    #[serde(default)]
    pub diagnostics: Vec<JsExtensionDiagnostic>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsDiscoveredResources {
    #[serde(default)]
    pub skill_paths: Vec<String>,
    #[serde(default)]
    pub prompt_paths: Vec<String>,
    #[serde(default)]
    pub theme_paths: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum JsResourceDiscoverReason {
    #[default]
    Startup,
    Reload,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsProviderOAuthManifest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_callback_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token_callback_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub get_api_key_callback_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modify_models_callback_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_subscription: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub uses_callback_server: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsProviderRegistration {
    pub plugin_id: String,
    pub path: String,
    pub name: String,
    pub config: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_simple_callback_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_models_callback_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<JsProviderOAuthManifest>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsMcpServerRegistration {
    pub plugin_id: String,
    pub path: String,
    pub name: String,
    pub config: Value,
}

impl fmt::Debug for JsMcpServerRegistration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JsMcpServerRegistration")
            .field("plugin_id", &self.plugin_id)
            .field("path", &self.path)
            .field("name", &self.name)
            .field("config", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum JsMcpServerMutation {
    Register {
        extension_path: String,
        name: String,
        config: Value,
    },
    Unregister {
        extension_path: String,
        name: String,
    },
}

impl fmt::Debug for JsMcpServerMutation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Register {
                extension_path,
                name,
                ..
            } => formatter
                .debug_struct("Register")
                .field("extension_path", extension_path)
                .field("name", name)
                .field("config", &"<redacted>")
                .finish(),
            Self::Unregister {
                extension_path,
                name,
            } => formatter
                .debug_struct("Unregister")
                .field("extension_path", extension_path)
                .field("name", name)
                .finish(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsExtensionDiagnostic {
    pub plugin_id: String,
    pub path: String,
    pub feature: String,
    pub status: JsExtensionSupportStatus,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum JsExtensionSupportStatus {
    Inactive,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsGenerationRequest {
    pub project_trusted: bool,
    pub agent_dir: String,
    #[serde(default)]
    pub extension_paths: Vec<String>,
    #[serde(default = "default_output_pad")]
    pub output_pad: u8,
    #[serde(default = "default_show_images")]
    pub show_images: bool,
    pub mode: PresentationMode,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<Value>,
    #[serde(default)]
    pub flag_values: std::collections::BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_server_mutations: Vec<JsMcpServerMutation>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub mcp_servers_changed: bool,
    #[serde(default)]
    pub reason: JsResourceDiscoverReason,
    #[serde(default, skip_serializing_if = "is_false")]
    pub offline: bool,
    #[serde(default = "default_json_object")]
    pub settings: Value,
}

const fn default_output_pad() -> u8 {
    1
}

const fn default_show_images() -> bool {
    true
}

const fn is_false(value: &bool) -> bool {
    !*value
}

fn default_json_object() -> Value {
    Value::Object(serde_json::Map::new())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsProjectTrustRequest {
    pub agent_dir: String,
    pub cwd: String,
    #[serde(default)]
    pub extension_paths: Vec<String>,
    #[serde(default = "default_project_trust_mode")]
    pub mode: PresentationMode,
}

const fn default_project_trust_mode() -> PresentationMode {
    PresentationMode::Print
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum JsProjectTrustDecision {
    Yes,
    No,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsProjectTrustError {
    pub path: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsProjectTrustOutcome {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<JsProjectTrustDecision>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub remember: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<JsProjectTrustError>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum JsHostOperation {
    PrepareGeneration {
        request: JsGenerationRequest,
    },
    EvaluateProjectTrust {
        request: JsProjectTrustRequest,
    },
    SnapshotHooks {
        generation_id: String,
        hook: String,
    },
    Invoke {
        invocation: JsInvocation,
    },
    InvokeHookBatch {
        invocation: JsHookBatchInvocation,
    },
    InvokeContextHookBatch {
        invocation: JsContextHookBatchInvocation,
    },
    InvokeStreamHookBatch {
        invocation: JsStreamHookBatchInvocation,
    },
    ReleaseStream {
        generation_id: String,
        stream_id: String,
    },
    Cancel {
        invocation_id: String,
    },
    RetireGeneration {
        generation_id: String,
    },
}

#[cfg(test)]
mod wire_tests {
    use std::sync::Arc;

    use pi_core::{StreamEvent, ToolExecutionMode};
    use pi_plugin::{AgentHook, PresentationMode};
    use serde_json::json;

    use super::{
        AGENT_HOOKS, JsGenerationRequest, JsHookBatchCallback, JsHookBatchInvocation,
        JsHostOperation, JsStreamHookBatchInvocation,
    };
    use crate::adapters::{JsToolResult, tool_result_value};

    #[test]
    fn every_validated_agent_hook_has_a_core_route() {
        for name in AGENT_HOOKS {
            assert!(
                AgentHook::from_name(name).is_some(),
                "missing route for {name}"
            );
        }
    }

    #[test]
    fn complete_tool_results_preserve_structured_content() {
        let wire = json!({
            "content": [{"type":"text", "text":"result"}],
            "structuredContent": {"answer":42, "nested":["value"]},
            "details": {"source":"extension"},
        });
        let parsed: JsToolResult = serde_json::from_value(wire.clone()).unwrap();
        let result: pi_core::ToolResult = parsed.try_into().unwrap();
        let expected_structured = wire["structuredContent"].to_string();
        let expected_details = wire["details"].to_string();
        assert_eq!(
            result
                .structured_content
                .as_deref()
                .map(|value| value.get()),
            Some(expected_structured.as_str())
        );
        assert_eq!(
            result.details.as_deref().map(|value| value.get()),
            Some(expected_details.as_str())
        );
        assert_eq!(
            tool_result_value(&result)["structuredContent"],
            wire["structuredContent"]
        );
    }

    #[test]
    fn complete_tool_results_distinguish_missing_structured_content_from_json_values() {
        for value in [
            None,
            Some(json!(null)),
            Some(json!(false)),
            Some(json!("")),
            Some(json!([])),
        ] {
            let mut wire = json!({"content":[{"type":"text","text":"result"}]});
            if let Some(value) = &value {
                wire["structuredContent"] = value.clone();
            }
            let parsed: JsToolResult = serde_json::from_value(wire).unwrap();
            let result: pi_core::ToolResult = parsed.try_into().unwrap();
            assert_eq!(
                result
                    .structured_content
                    .as_deref()
                    .map(|value| value.get()),
                value.as_ref().map(|value| value.to_string()).as_deref()
            );
        }
    }

    #[test]
    fn host_notification_fields_use_camel_case() {
        let cancel = serde_json::to_value(JsHostOperation::Cancel {
            invocation_id: "invocation-1".to_string(),
        })
        .unwrap();
        assert_eq!(cancel["invocationId"], "invocation-1");
        assert!(cancel.get("invocation_id").is_none());

        let retire = serde_json::to_value(JsHostOperation::RetireGeneration {
            generation_id: "generation-1".to_string(),
        })
        .unwrap();
        assert_eq!(retire["generationId"], "generation-1");
        assert!(retire.get("generation_id").is_none());

        let snapshot = serde_json::to_value(JsHostOperation::SnapshotHooks {
            generation_id: "generation-1".to_string(),
            hook: "agent_end".to_string(),
        })
        .unwrap();
        assert_eq!(snapshot["type"], "snapshotHooks");
        assert_eq!(snapshot["generationId"], "generation-1");
        assert_eq!(snapshot["hook"], "agent_end");

        let batch = serde_json::to_value(JsHostOperation::InvokeHookBatch {
            invocation: JsHookBatchInvocation {
                invocation_id: "invocation-2".to_string(),
                generation_id: "generation-1".to_string(),
                hook: "message_update".to_string(),
                callbacks: vec![JsHookBatchCallback {
                    callback_id: "callback-1".to_string(),
                    context: json!({ "pluginId": "extension" }),
                }],
                event: json!({ "type": "message_update" }),
            },
        })
        .unwrap();
        assert_eq!(batch["type"], "invokeHookBatch");
        assert_eq!(batch["invocation"]["invocationId"], "invocation-2");
        assert_eq!(
            batch["invocation"]["callbacks"][0]["callbackId"],
            "callback-1"
        );

        let stream = serde_json::to_value(JsHostOperation::InvokeStreamHookBatch {
            invocation: JsStreamHookBatchInvocation {
                invocation_id: "invocation-3".to_string(),
                generation_id: "generation-1".to_string(),
                callbacks: Vec::new().into(),
                stream_id: "stream-1".to_string(),
                initial_message: None,
                update: Arc::new(StreamEvent::TextDelta {
                    content_index: 0,
                    delta: "delta".to_string(),
                }),
            },
        })
        .unwrap();
        assert_eq!(stream["type"], "invokeStreamHookBatch");
        assert_eq!(stream["invocation"]["streamId"], "stream-1");
        assert!(stream["invocation"].get("initialMessage").is_none());
        assert_eq!(stream["invocation"]["update"]["type"], "textDelta");
    }

    #[test]
    fn generation_request_contains_only_resolved_extension_paths() {
        let prepare = serde_json::to_value(JsHostOperation::PrepareGeneration {
            request: JsGenerationRequest {
                project_trusted: true,
                agent_dir: "/agent".to_string(),
                extension_paths: vec!["/extensions/example.ts".to_string()],
                output_pad: 1,
                show_images: true,
                mode: PresentationMode::Print,
                cwd: "/workspace".to_string(),
                workspace: None,
                flag_values: std::collections::BTreeMap::from([(
                    "fixture".to_string(),
                    json!(true),
                )]),
                mcp_server_mutations: Vec::new(),
                mcp_servers_changed: false,
                reason: super::JsResourceDiscoverReason::Startup,
                offline: false,
                settings: json!({
                    "compaction": { "enabled": true, "reserveTokens": 8192 }
                }),
            },
        })
        .unwrap();
        let request = &prepare["request"];

        assert_eq!(request["extensionPaths"][0], "/extensions/example.ts");
        assert_eq!(request["projectTrusted"], true);
        assert_eq!(request["agentDir"], "/agent");
        assert_eq!(request["mode"], "print");
        assert_eq!(request["cwd"], "/workspace");
        assert_eq!(request["flagValues"]["fixture"], true);
        assert_eq!(request["settings"]["compaction"]["reserveTokens"], 8192);
        assert!(request.get("mcpServerMutations").is_none());
        assert!(request.get("mcpServersChanged").is_none());
        assert!(request.get("explicitPaths").is_none());
        assert!(request.get("discoverExtensions").is_none());
    }

    #[test]
    fn project_trust_request_and_outcome_use_camel_case_wire() {
        let operation = serde_json::to_value(JsHostOperation::EvaluateProjectTrust {
            request: super::JsProjectTrustRequest {
                agent_dir: "/agent".to_string(),
                cwd: "/workspace".to_string(),
                extension_paths: vec!["/extensions/trust.ts".to_string()],
                mode: PresentationMode::Tui,
            },
        })
        .unwrap();
        assert_eq!(operation["type"], "evaluateProjectTrust");
        assert_eq!(operation["request"]["agentDir"], "/agent");
        assert_eq!(operation["request"]["cwd"], "/workspace");
        assert_eq!(operation["request"]["mode"], "tui");
        assert_eq!(
            operation["request"]["extensionPaths"][0],
            "/extensions/trust.ts"
        );

        let outcome: super::JsProjectTrustOutcome = serde_json::from_value(json!({
            "decision": "yes",
            "remember": true,
            "errors": [{"path": "/extensions/bad.ts", "message": "boom"}],
        }))
        .unwrap();
        assert_eq!(outcome.decision, Some(super::JsProjectTrustDecision::Yes));
        assert!(outcome.remember);
        assert_eq!(outcome.errors.len(), 1);
    }

    #[test]
    fn mcp_mutation_wire_uses_extension_path_and_redacts_debug_config() {
        let mutation = super::JsMcpServerMutation::Register {
            extension_path: "/extensions/example.ts".to_string(),
            name: "docs".to_string(),
            config: json!({"headers":{"Authorization":"secret-marker"}}),
        };
        let wire = serde_json::to_value(&mutation).unwrap();
        assert_eq!(wire["type"], "register");
        assert_eq!(wire["extensionPath"], "/extensions/example.ts");
        assert_eq!(wire["name"], "docs");
        let debug = format!("{mutation:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("secret-marker"));
    }

    #[test]
    fn canonical_contract_types_keep_javascript_wire_shape() {
        assert_eq!(
            serde_json::to_value(ToolExecutionMode::Sequential).unwrap(),
            json!("sequential")
        );
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsAgentPluginManifest {
    pub id: String,
    #[serde(default)]
    pub tools: Vec<JsToolManifest>,
    #[serde(default)]
    pub commands: Vec<JsCommandManifest>,
    #[serde(default)]
    pub hooks: Vec<JsHookManifest>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsProviderPluginManifest {
    pub id: String,
    #[serde(default)]
    pub hooks: Vec<JsHookManifest>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsSessionPluginManifest {
    pub id: String,
    #[serde(default)]
    pub hooks: Vec<JsHookManifest>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsHookManifest {
    pub name: String,
    pub callback_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsHookSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    pub plugin_id: String,
    pub callback_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsCommandManifest {
    pub callback_id: String,
    pub name: String,
    pub invocation_name: String,
    pub description: String,
    #[serde(default)]
    pub argument_hint: Option<String>,
    #[serde(default)]
    pub source_info: Option<pi_plugin::CommandSourceInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsToolManifest {
    pub callback_id: String,
    #[serde(default)]
    pub prepare_callback_id: Option<String>,
    pub name: String,
    pub label: String,
    pub description: String,
    pub parameters: Value,
    #[serde(default)]
    pub prompt_snippet: Option<String>,
    #[serde(default)]
    pub prompt_guidelines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<pi_plugin::ToolNamespace>,
    #[serde(default)]
    pub execution_mode: ToolExecutionMode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsInvocation {
    pub invocation_id: String,
    pub generation_id: String,
    pub callback_id: String,
    pub kind: JsInvocationKind,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsHookBatchInvocation {
    pub invocation_id: String,
    pub generation_id: String,
    pub hook: String,
    pub callbacks: Vec<JsHookBatchCallback>,
    pub event: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsContextHookBatchInvocation {
    pub invocation_id: String,
    pub generation_id: String,
    pub callbacks: Vec<JsHookBatchCallback>,
    pub messages: Arc<Vec<Message>>,
}

/// A batch yields at the first replacement so Rust validates/normalizes it
/// before the next callback. Null is an invalid replacement, not an absent one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsContextHookBatchResult {
    pub processed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement: Option<JsContextReplacement>,
    #[serde(default)]
    pub errors: Vec<JsHookBatchError>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsContextReplacement {
    pub messages: Value,
}

/// Compact wire payload for high-frequency assistant stream hooks.
///
/// The cumulative message is sent only when a stream is first observed. Each
/// subsequent invocation carries the provider delta directly, allowing the JS
/// host to retain chunked state and materialize a snapshot only when a callback
/// actually reads one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsStreamHookBatchInvocation {
    pub invocation_id: String,
    pub generation_id: String,
    pub callbacks: Arc<[JsHookBatchCallback]>,
    pub stream_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_message: Option<Box<AssistantMessage>>,
    pub update: Arc<StreamEvent>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsHookBatchCallback {
    pub callback_id: String,
    pub context: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsHookBatchResult {
    #[serde(default)]
    pub errors: Vec<JsHookBatchError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsHookBatchError {
    pub callback_id: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum JsInvocationKind {
    Tool,
    UserBash,
    ToolPrepareArguments,
    Command,
    AgentHook,
    ProviderHook,
    ProviderStream,
    ProviderRefreshModels,
    #[serde(rename = "providerOAuth")]
    ProviderOAuth,
    SessionHook,
}

pub type JsProviderStreamSink =
    Arc<dyn Fn(Result<StreamEvent, pi_plugin::ProviderError>) + Send + Sync>;

pub(crate) fn is_batched_agent_observer(name: &str) -> bool {
    matches!(
        name,
        "agent_start"
            | "agent_end"
            | "agent_settled"
            | "turn_start"
            | "message_start"
            | "message_update"
            | "tool_execution_start"
            | "tool_execution_update"
            | "tool_execution_end"
    )
}

const PROVIDER_HOOKS: &[&str] = &[
    "before_provider_request",
    "before_provider_headers",
    "after_provider_response",
];
pub(crate) const AGENT_HOOKS: &[&str] = &[
    "input",
    "before_agent_start",
    "agent_start",
    "agent_end",
    "agent_settled",
    "agent_before_settle",
    "turn_start",
    "turn_end",
    "message_start",
    "message_update",
    "message_end",
    "tool_execution_start",
    "tool_execution_update",
    "tool_execution_end",
    "context",
    "tool_call",
    "tool_result",
];

pub(crate) const SESSION_HOOKS: &[&str] = &[
    "session_start",
    "model_select",
    "thinking_level_select",
    "user_bash",
    "session_info_changed",
    "session_before_switch",
    "session_before_fork",
    "session_before_compact",
    "session_compact",
    "session_compact_failed",
    "session_shutdown",
    "session_before_tree",
    "session_tree",
];

pub(crate) fn validate_manifest(
    generation_id: &str,
    agent_plugins: &[JsAgentPluginManifest],
    provider_plugins: &[JsProviderPluginManifest],
    provider_registrations: &[JsProviderRegistration],
    mcp_server_registrations: &[JsMcpServerRegistration],
    session_plugins: &[JsSessionPluginManifest],
) -> Result<(), JsPluginError> {
    if generation_id.trim().is_empty() {
        return Err(JsPluginError::InvalidManifest(
            "generationId must not be empty".to_string(),
        ));
    }
    let mut callback_ids = HashSet::new();
    let mut agent_ids = HashSet::new();
    for plugin in agent_plugins {
        if !agent_ids.insert(plugin.id.as_str()) {
            return Err(JsPluginError::InvalidManifest(format!(
                "duplicate agent plugin id: {}",
                plugin.id
            )));
        }
        validate_agent_plugin(plugin, &mut callback_ids)?;
    }
    let mut provider_ids = HashSet::new();
    for plugin in provider_plugins {
        if !provider_ids.insert(plugin.id.as_str()) {
            return Err(JsPluginError::InvalidManifest(format!(
                "duplicate provider plugin id: {}",
                plugin.id
            )));
        }
        validate_hooks(
            "provider",
            &plugin.id,
            &plugin.hooks,
            PROVIDER_HOOKS,
            &mut callback_ids,
        )?;
    }
    for registration in provider_registrations {
        if registration.plugin_id.trim().is_empty() {
            return Err(JsPluginError::InvalidManifest(
                "provider registration pluginId must not be empty".to_string(),
            ));
        }
        if registration.path.trim().is_empty() {
            return Err(JsPluginError::InvalidManifest(format!(
                "provider registration {} path must not be empty",
                registration.plugin_id
            )));
        }
        if registration.name.trim().is_empty() {
            return Err(JsPluginError::InvalidManifest(format!(
                "provider registration {} name must not be empty",
                registration.plugin_id
            )));
        }
        if !registration.config.is_object() {
            return Err(JsPluginError::InvalidManifest(format!(
                "provider registration {}/{} config must be an object",
                registration.plugin_id, registration.name
            )));
        }
        if let Some(callback_id) = &registration.stream_simple_callback_id {
            validate_callback_id(callback_id, &mut callback_ids)?;
        }
        if let Some(callback_id) = &registration.refresh_models_callback_id {
            validate_callback_id(callback_id, &mut callback_ids)?;
        }
        if let Some(oauth) = &registration.oauth {
            for callback_id in [
                oauth.login_callback_id.as_deref(),
                oauth.refresh_token_callback_id.as_deref(),
                oauth.get_api_key_callback_id.as_deref(),
                oauth.modify_models_callback_id.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                validate_callback_id(callback_id, &mut callback_ids)?;
            }
        }
    }
    let mut mcp_names = HashSet::new();
    for registration in mcp_server_registrations {
        if registration.plugin_id.trim().is_empty() {
            return Err(JsPluginError::InvalidManifest(
                "MCP server registration pluginId must not be empty".to_string(),
            ));
        }
        if !agent_ids.contains(registration.plugin_id.as_str()) {
            return Err(JsPluginError::InvalidManifest(format!(
                "MCP server registration {} has no matching agent plugin owner",
                registration.plugin_id
            )));
        }
        if registration.path.trim().is_empty() {
            return Err(JsPluginError::InvalidManifest(format!(
                "MCP server registration {} path must not be empty",
                registration.plugin_id
            )));
        }
        if registration.name.trim().is_empty() {
            return Err(JsPluginError::InvalidManifest(format!(
                "MCP server registration {} name must not be empty",
                registration.plugin_id
            )));
        }
        if !registration.config.is_object() {
            return Err(JsPluginError::InvalidManifest(format!(
                "MCP server registration {}/{} config must be an object",
                registration.plugin_id, registration.name
            )));
        }
        if !mcp_names.insert(registration.name.as_str()) {
            return Err(JsPluginError::InvalidManifest(format!(
                "duplicate MCP server registration: {}",
                registration.name
            )));
        }
    }
    let mut session_ids = HashSet::new();
    for plugin in session_plugins {
        if !session_ids.insert(plugin.id.as_str()) {
            return Err(JsPluginError::InvalidManifest(format!(
                "duplicate session plugin id: {}",
                plugin.id
            )));
        }
        validate_hooks(
            "session",
            &plugin.id,
            &plugin.hooks,
            SESSION_HOOKS,
            &mut callback_ids,
        )?;
    }
    Ok(())
}

fn validate_agent_plugin(
    plugin: &JsAgentPluginManifest,
    callback_ids: &mut HashSet<String>,
) -> Result<(), JsPluginError> {
    if plugin.id.trim().is_empty() {
        return Err(JsPluginError::InvalidManifest(
            "agent plugin id must not be empty".to_string(),
        ));
    }
    for tool in &plugin.tools {
        if tool.callback_id.trim().is_empty() {
            return Err(JsPluginError::InvalidManifest(format!(
                "tool {} callbackId must not be empty",
                tool.name
            )));
        }
        if tool.name.trim().is_empty() {
            return Err(JsPluginError::InvalidManifest(format!(
                "agent plugin {} has a tool with an empty name",
                plugin.id
            )));
        }
        if !tool.parameters.is_object() {
            return Err(JsPluginError::InvalidManifest(format!(
                "tool {} parameters must be a JSON schema object",
                tool.name
            )));
        }
        validate_callback_id(&tool.callback_id, callback_ids)?;
        if let Some(callback_id) = &tool.prepare_callback_id {
            if callback_id.trim().is_empty() {
                return Err(JsPluginError::InvalidManifest(format!(
                    "tool {} prepareCallbackId must not be empty",
                    tool.name
                )));
            }
            validate_callback_id(callback_id, callback_ids)?;
        }
    }
    for command in &plugin.commands {
        if command.callback_id.trim().is_empty()
            || command.name.trim().is_empty()
            || command.invocation_name.trim().is_empty()
        {
            return Err(JsPluginError::InvalidManifest(format!(
                "agent plugin {} has an invalid command",
                plugin.id
            )));
        }
        validate_callback_id(&command.callback_id, callback_ids)?;
    }
    validate_hooks(
        "agent",
        &plugin.id,
        &plugin.hooks,
        AGENT_HOOKS,
        callback_ids,
    )?;
    Ok(())
}

fn validate_hooks(
    kind: &str,
    id: &str,
    hooks: &[JsHookManifest],
    supported: &[&str],
    callback_ids: &mut HashSet<String>,
) -> Result<(), JsPluginError> {
    if id.trim().is_empty() {
        return Err(JsPluginError::InvalidManifest(format!(
            "{kind} plugin id must not be empty"
        )));
    }
    if hooks
        .iter()
        .any(|hook| hook.name.trim().is_empty() || hook.callback_id.trim().is_empty())
    {
        return Err(JsPluginError::InvalidManifest(format!(
            "{kind} plugin {id} has an invalid hook"
        )));
    }
    for hook in hooks {
        if !supported.contains(&hook.name.as_str()) {
            return Err(JsPluginError::InvalidManifest(format!(
                "unsupported {kind} hook for plugin {id}: {}",
                hook.name
            )));
        }
        validate_callback_id(&hook.callback_id, callback_ids)?;
    }
    Ok(())
}

fn validate_callback_id(
    callback_id: &str,
    callback_ids: &mut HashSet<String>,
) -> Result<(), JsPluginError> {
    if callback_id.trim().is_empty() {
        return Err(JsPluginError::InvalidManifest(
            "callback id must not be empty".to_string(),
        ));
    }
    if !callback_ids.insert(callback_id.to_string()) {
        return Err(JsPluginError::InvalidManifest(format!(
            "duplicate callback id: {callback_id}"
        )));
    }
    Ok(())
}
