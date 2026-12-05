mod context;
mod custom_provider;
#[allow(dead_code)] // Prepared privately for the Task 11 raw-path cutover.
mod raw_protocol;
#[cfg(test)]
mod tool_result_patch_tests;

pub use context::*;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_core::session::{AgentMessage, CompactionEntry, CompactionSettings, SharedSessionRecord};
use pi_core::{
    AbortSignal, AssistantMessage, AssistantStreamId, ContentBlock, CustomMessage,
    CustomMessageContent, ImageContent, Message, PluginId, RunId, StreamEvent, ToolCallId,
    ToolExecutionMode, ToolResult, ToolSpec, Usage,
};
use pi_plugin::{
    AfterProviderResponseEvent, AgentEndEvent, AgentHook, AgentHookInterests, AgentPluginContext,
    AgentSettledEvent, AgentStartEvent, BeforeAgentStartEvent, BeforeAgentStartPatch,
    BeforeProviderHeadersEvent, BeforeProviderRequestEvent, Command, CommandContext, CommandError,
    CommandOutcome, CommandSpec, ContextEvent, ContextHookBatch, ContextPatch, InputContext,
    InputEvent, InputPatch, InputSource, InputStreamingBehavior, MessageEndEvent, MessageEndPatch,
    MessageStartEvent, MessageUpdateEvent, Plugin, PluginError, Provider, ProviderPlugin,
    ProviderPluginContext, RegisterContext, Tool, ToolCallEvent, ToolCallPatch, ToolContext,
    ToolError, ToolExecutionEndEvent, ToolExecutionStartEvent, ToolExecutionUpdateEvent,
    ToolResultEvent, ToolResultPatch, ToolUpdateSink, TurnEndEvent, TurnStartEvent,
};
use pi_plugin::{
    SessionBeforeCompactEvent, SessionBeforeCompactResult, SessionBeforeForkEvent,
    SessionBeforeForkResult, SessionBeforeSwitchEvent, SessionBeforeSwitchResult,
    SessionBeforeTreeEvent, SessionBeforeTreeResult, SessionCompactEvent,
    SessionCompactFailedEvent, SessionForkPosition, SessionInfoChangedEvent, SessionPluginContext,
    SessionShutdownEvent, SessionShutdownReason, SessionStartEvent, SessionStartReason,
    SessionSwitchReason, SessionTreeEvent, SessionTreeSummary,
};
use pi_utils::time::unix_timestamp_ms as now_ms;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Value, json};

static NEXT_JS_INVOCATION_ID: AtomicU64 = AtomicU64::new(1);
fn raw_from_value(value: &Value) -> Result<Arc<RawValue>, String> {
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    pi_core::json::parse_raw_value(&bytes).map_err(|error| error.to_string())
}

fn deserialize_json<T>(bytes: &[u8]) -> Result<T, serde_json::Error>
where
    T: for<'de> Deserialize<'de>,
{
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    deserializer.disable_recursion_limit();
    let value = T::deserialize(serde_stacker::Deserializer::new(&mut deserializer))?;
    deserializer.end()?;
    Ok(value)
}

fn serialize_json_value<T: Serialize>(value: &T) -> Result<Value, serde_json::Error> {
    deserialize_json(&serde_json::to_vec(value)?)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoundaryBeforeSettleEventRef<'a> {
    #[serde(flatten)]
    state: &'a pi_plugin::BoundaryState,
    #[serde(rename = "type")]
    event_type: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoundaryTurnEventRef<'a> {
    #[serde(flatten)]
    state: &'a pi_plugin::BoundaryState,
    #[serde(rename = "type")]
    event_type: &'static str,
    turn_index: u64,
    message: &'a Arc<AssistantMessage>,
    tool_results: &'a [pi_core::ToolResultMessage],
    message_entry_id: &'a Option<String>,
    tool_result_entry_ids: &'a [String],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsFileOperationsRef<'a> {
    read: Vec<&'a str>,
    written: Vec<&'a str>,
    edited: Vec<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsCompactionPreparationRef<'a> {
    first_kept_entry_id: Option<&'a str>,
    messages_to_summarize: &'a [AgentMessage],
    turn_prefix_messages: &'a [AgentMessage],
    retained_tail: &'a [AgentMessage],
    is_split_turn: bool,
    tokens_before: u64,
    previous_summary: Option<&'a str>,
    #[serde(rename = "fileOps")]
    file_operations: JsFileOperationsRef<'a>,
    settings: &'a CompactionSettings,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsSessionBeforeCompactEventRef<'a> {
    #[serde(rename = "type")]
    event_type: &'static str,
    preparation: JsCompactionPreparationRef<'a>,
    branch_entries: &'a [SharedSessionRecord],
    custom_instructions: Option<&'a str>,
    reason: pi_core::session::CompactionReason,
    will_retry: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsTreePreparationRef<'a> {
    target_id: Option<&'a str>,
    old_leaf_id: Option<&'a str>,
    common_ancestor_id: Option<&'a str>,
    entries_to_summarize: &'a [SharedSessionRecord],
    user_wants_summary: bool,
    custom_instructions: Option<&'a str>,
    replace_instructions: bool,
    label: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsSessionBeforeTreeEventRef<'a> {
    #[serde(rename = "type")]
    event_type: &'static str,
    preparation: JsTreePreparationRef<'a>,
}

fn hook_invocation_payload(name: &str, context: Value, event: Value) -> Value {
    let mut payload = serde_json::Map::new();
    payload.insert("hook".to_string(), Value::String(name.to_string()));
    payload.insert("context".to_string(), context);
    payload.insert("event".to_string(), event);
    Value::Object(payload)
}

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
    pub workspace: Option<pi_core::WorkspaceSpec>,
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
        let parsed: super::JsToolResult = serde_json::from_value(wire.clone()).unwrap();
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
            super::tool_result_value(&result)["structuredContent"],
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
            let parsed: super::JsToolResult = serde_json::from_value(wire).unwrap();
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

#[async_trait]
pub trait JsProviderCredentialResolver: Send + Sync {
    async fn resolve_api_key(
        &self,
        signal: &AbortSignal,
    ) -> Result<Option<String>, pi_plugin::ProviderError>;

    async fn is_available(&self, signal: &AbortSignal) -> Result<bool, pi_plugin::ProviderError> {
        Ok(self.resolve_api_key(signal).await?.is_some())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("JavaScript callback failed: {message}")]
pub struct JsCallbackError {
    pub message: String,
}

impl JsCallbackError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

#[async_trait]
pub trait JsCallbackDispatcher: Send + Sync {
    async fn snapshot_hooks(
        &self,
        _generation_id: &str,
        _hook: &str,
    ) -> Result<Option<Vec<JsHookSnapshot>>, JsCallbackError> {
        Ok(None)
    }

    async fn invoke(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
    ) -> Result<Value, JsCallbackError>;

    async fn invoke_with_tool_updates(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
        _updates: ToolUpdateSink,
    ) -> Result<Value, JsCallbackError> {
        self.invoke(invocation, context).await
    }

    async fn invoke_with_bash_output(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
        _output: pi_plugin::BashOutputSink,
    ) -> Result<Value, JsCallbackError> {
        self.invoke(invocation, context).await
    }

    async fn invoke_provider_stream(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
        _sink: JsProviderStreamSink,
    ) -> Result<Value, JsCallbackError> {
        self.invoke(invocation, context).await
    }

    async fn invoke_context_hook_batch(
        &self,
        invocation: JsContextHookBatchInvocation,
        context: PluginContextHandle,
    ) -> Result<JsContextHookBatchResult, JsCallbackError> {
        let mut result = JsContextHookBatchResult {
            processed: 0,
            replacement: None,
            errors: Vec::new(),
        };
        for callback in invocation.callbacks {
            let response = self
                .invoke(
                    JsInvocation {
                        invocation_id: invocation.invocation_id.clone(),
                        generation_id: invocation.generation_id.clone(),
                        callback_id: callback.callback_id.clone(),
                        kind: JsInvocationKind::AgentHook,
                        payload: json!({ "hook": "context", "context": callback.context,
                    "event": { "type": "context", "messages": invocation.messages } }),
                    },
                    context.clone(),
                )
                .await;
            result.processed += 1;
            match response {
                Ok(response) => {
                    if let Some(messages) = response.get("messages") {
                        result.replacement = Some(JsContextReplacement {
                            messages: messages.clone(),
                        });
                        break;
                    }
                }
                Err(error) => result.errors.push(JsHookBatchError {
                    callback_id: callback.callback_id,
                    message: error.message,
                }),
            }
        }
        Ok(result)
    }

    /// Executes observer hooks in registration order. Dispatchers that cross
    /// a process or language seam can override this to encode the shared event
    /// once; the default keeps lightweight in-process adapters compatible.
    async fn invoke_hook_batch(
        &self,
        invocation: JsHookBatchInvocation,
        context: PluginContextHandle,
    ) -> Result<JsHookBatchResult, JsCallbackError> {
        let mut errors = Vec::new();
        for callback in invocation.callbacks {
            let callback_id = callback.callback_id;
            let result = self
                .invoke(
                    JsInvocation {
                        invocation_id: invocation.invocation_id.clone(),
                        generation_id: invocation.generation_id.clone(),
                        callback_id: callback_id.clone(),
                        kind: JsInvocationKind::AgentHook,
                        payload: json!({
                            "hook": invocation.hook.clone(),
                            "context": callback.context,
                            "event": invocation.event.clone(),
                        }),
                    },
                    context.clone(),
                )
                .await;
            if let Err(error) = result {
                errors.push(JsHookBatchError {
                    callback_id,
                    message: error.message,
                });
            }
        }
        Ok(JsHookBatchResult { errors })
    }

    async fn invoke_stream_hook_batch(
        &self,
        invocation: JsStreamHookBatchInvocation,
        context: PluginContextHandle,
    ) -> Result<JsHookBatchResult, JsCallbackError> {
        let event = json!({
            "type": "message_update",
            "streamId": invocation.stream_id,
            "initialMessage": invocation.initial_message,
            "update": invocation.update,
        });
        self.invoke_hook_batch(
            JsHookBatchInvocation {
                invocation_id: invocation.invocation_id,
                generation_id: invocation.generation_id,
                hook: "message_update".to_string(),
                callbacks: invocation.callbacks.to_vec(),
                event,
            },
            context,
        )
        .await
    }

    fn cancel(&self, _invocation_id: &str) {}

    fn release_stream(&self, _generation_id: &str, _stream_id: &str) {}

    fn retire_generation(&self, _generation_id: &str) {}
}

#[async_trait]
pub trait JsPluginHost: JsCallbackDispatcher {
    async fn prepare_generation(
        &self,
        request: JsGenerationRequest,
    ) -> Result<JsGenerationManifest, JsCallbackError>;

    async fn evaluate_project_trust(
        &self,
        _request: JsProjectTrustRequest,
    ) -> Result<JsProjectTrustOutcome, JsCallbackError> {
        Ok(JsProjectTrustOutcome::default())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum JsPluginError {
    #[error("invalid JavaScript plugin manifest: {0}")]
    InvalidManifest(String),
}

pub struct JsPluginGeneration {
    lease: Arc<JsGenerationLease>,
    plugins: Vec<Arc<dyn Plugin>>,
    provider_plugins: Vec<Arc<dyn ProviderPlugin>>,
    provider_registrations: Vec<JsProviderRegistration>,
    provider_resolvers: custom_provider::SharedProviderResolvers,
    custom_providers: Vec<Arc<custom_provider::JsCustomProvider>>,
    mcp_server_registrations: Vec<JsMcpServerRegistration>,
    discovered_resources: JsDiscoveredResources,
    diagnostics: Vec<JsExtensionDiagnostic>,
}

impl JsPluginGeneration {
    pub fn prepare_with_host(
        manifest: JsGenerationManifest,
        host: Arc<dyn JsPluginHost>,
    ) -> Result<Self, JsPluginError> {
        Self::prepare(manifest, Arc::new(HostCallbackDispatcher { host }))
    }

    pub fn prepare(
        manifest: JsGenerationManifest,
        dispatcher: Arc<dyn JsCallbackDispatcher>,
    ) -> Result<Self, JsPluginError> {
        let JsGenerationManifest {
            generation_id,
            dynamic_hooks,
            agent_plugins,
            provider_plugins,
            provider_registrations,
            mcp_server_registrations,
            session_plugins,
            discovered_resources,
            diagnostics,
        } = manifest;
        let lease = Arc::new(JsGenerationLease {
            generation_id,
            dispatcher,
        });
        validate_manifest(
            &lease.generation_id,
            &agent_plugins,
            &provider_plugins,
            &provider_registrations,
            &mcp_server_registrations,
            &session_plugins,
        )?;
        let context_batch = Arc::new(JsContextHooks {
            lease: Arc::clone(&lease),
            dynamic_hooks,
            hooks: agent_plugins
                .iter()
                .map(|plugin| {
                    let plugin_id = PluginId::new(plugin.id.clone());
                    let hooks = plugin
                        .hooks
                        .iter()
                        .filter(|hook| hook.name == "context")
                        .map(|hook| JsAgentHook {
                            source_path: None,
                            plugin_id: plugin_id.clone(),
                            name: hook.name.clone(),
                            callback_id: hook.callback_id.clone(),
                        })
                        .collect();
                    (plugin_id, hooks)
                })
                .collect(),
        });
        // JavaScript extensions are one contiguous generation contribution.
        // Route only observer hooks through the first adapter so callbacks can
        // share one encoded event and one host crossing. Chained/mutating hooks
        // remain on their owning adapter and retain the typed driver semantics.
        let mut generation_observer_hooks = Some(
            agent_plugins
                .iter()
                .flat_map(|plugin| {
                    let plugin_id = PluginId::new(plugin.id.clone());
                    plugin
                        .hooks
                        .iter()
                        .filter(|hook| is_batched_agent_observer(&hook.name))
                        .map(move |hook| JsAgentHook {
                            source_path: None,
                            plugin_id: plugin_id.clone(),
                            name: hook.name.clone(),
                            callback_id: hook.callback_id.clone(),
                        })
                })
                .collect::<Vec<_>>(),
        );
        let mut generation_dynamic_hooks = dynamic_hooks.then(|| {
            agent_plugins
                .iter()
                .flat_map(|plugin| {
                    let plugin_id = PluginId::new(plugin.id.clone());
                    plugin.hooks.iter().map(move |hook| JsAgentHook {
                        source_path: None,
                        plugin_id: plugin_id.clone(),
                        name: hook.name.clone(),
                        callback_id: hook.callback_id.clone(),
                    })
                })
                .collect::<Vec<_>>()
        });
        let mut agent_plugins = agent_plugins;
        let mut session_hooks = std::collections::HashMap::new();
        let mut session_position = 0;
        for session in session_plugins {
            if let Some(index) = agent_plugins
                .iter()
                .position(|agent| agent.id == session.id)
            {
                if index < session_position {
                    return Err(JsPluginError::InvalidManifest(
                        "Agent and Session plugin orders conflict".into(),
                    ));
                }
                session_position = index + 1;
            } else {
                agent_plugins.insert(
                    session_position,
                    JsAgentPluginManifest {
                        id: session.id.clone(),
                        tools: Vec::new(),
                        commands: Vec::new(),
                        hooks: Vec::new(),
                    },
                );
                session_position += 1;
            }
            let plugin_id = PluginId::new(session.id.clone());
            session_hooks.insert(
                session.id,
                session
                    .hooks
                    .into_iter()
                    .map(|hook| JsAgentHook {
                        source_path: None,
                        plugin_id: plugin_id.clone(),
                        name: hook.name,
                        callback_id: hook.callback_id,
                    })
                    .collect::<Vec<_>>(),
            );
        }
        let mut generation_session_hooks = dynamic_hooks.then(|| {
            agent_plugins
                .iter()
                .flat_map(|plugin| session_hooks.get(&plugin.id).cloned().unwrap_or_default())
                .collect::<Vec<_>>()
        });
        let agent_plugins = agent_plugins
            .into_iter()
            .enumerate()
            .map(|(index, plugin)| {
                let JsAgentPluginManifest {
                    id,
                    tools,
                    commands,
                    hooks,
                } = plugin;
                let mut session_hooks = session_hooks.remove(&id).unwrap_or_default();
                let plugin_id = PluginId::new(id);
                let tools = tools
                    .into_iter()
                    .map(|tool| Arc::new(JsTool::new(tool, Arc::clone(&lease))))
                    .collect();
                let commands = commands
                    .into_iter()
                    .map(|command| {
                        Arc::new(JsCommand::new(command, Arc::clone(&lease))) as Arc<dyn Command>
                    })
                    .collect();
                let mut hooks = if dynamic_hooks {
                    if index == 0 {
                        generation_dynamic_hooks.take().unwrap_or_default()
                    } else {
                        Vec::new()
                    }
                } else {
                    hooks
                        .into_iter()
                        .filter(|hook| !is_batched_agent_observer(&hook.name))
                        .map(|hook| JsAgentHook {
                            source_path: None,
                            plugin_id: plugin_id.clone(),
                            name: hook.name,
                            callback_id: hook.callback_id,
                        })
                        .collect::<Vec<_>>()
                };
                if dynamic_hooks {
                    session_hooks = if index == 0 {
                        generation_session_hooks.take().unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                } else if index == 0 {
                    hooks.extend(generation_observer_hooks.take().unwrap_or_default());
                }
                Arc::new(JsPlugin {
                    id: plugin_id,
                    session_hooks,
                    tools,
                    commands,
                    hooks,
                    dynamic_hooks: dynamic_hooks && index == 0,
                    context_batch: Arc::clone(&context_batch),
                    lease: Arc::clone(&lease),
                    active_streams: Mutex::new(HashMap::new()),
                    boundary_snapshots: Mutex::new(HashMap::new()),
                }) as Arc<dyn Plugin>
            })
            .collect();
        let mut provider_plugins = if dynamic_hooks {
            provider_plugins
                .first()
                .map(|first| {
                    let hooks = provider_plugins
                        .iter()
                        .flat_map(|plugin| {
                            let plugin_id = PluginId::new(plugin.id.clone());
                            plugin.hooks.iter().map(move |hook| JsAgentHook {
                                source_path: None,
                                plugin_id: plugin_id.clone(),
                                name: hook.name.clone(),
                                callback_id: hook.callback_id.clone(),
                            })
                        })
                        .collect();
                    vec![Arc::new(JsProviderPlugin {
                        id: PluginId::new(first.id.clone()),
                        hooks,
                        dynamic_hooks: true,
                        lease: Arc::clone(&lease),
                    }) as Arc<dyn ProviderPlugin>]
                })
                .unwrap_or_default()
        } else {
            provider_plugins
                .into_iter()
                .map(|plugin| {
                    let plugin_id = PluginId::new(plugin.id);
                    let hooks = plugin
                        .hooks
                        .into_iter()
                        .map(|hook| JsAgentHook {
                            source_path: None,
                            plugin_id: plugin_id.clone(),
                            name: hook.name,
                            callback_id: hook.callback_id,
                        })
                        .collect();
                    Arc::new(JsProviderPlugin {
                        id: plugin_id,
                        hooks,
                        dynamic_hooks: false,
                        lease: Arc::clone(&lease),
                    }) as Arc<dyn ProviderPlugin>
                })
                .collect()
        };
        let provider_resolvers: custom_provider::SharedProviderResolvers =
            Arc::new(std::sync::RwLock::new(std::collections::BTreeMap::new()));
        let (custom_provider_plugin, custom_providers) =
            custom_provider::JsCustomProvidersPlugin::from_registrations(
                &provider_registrations,
                &lease,
                &provider_resolvers,
            );
        if let Some(plugin) = custom_provider_plugin {
            provider_plugins.push(plugin);
        }

        Ok(Self {
            lease,
            plugins: agent_plugins,
            provider_plugins,
            provider_registrations,
            provider_resolvers,
            custom_providers,
            mcp_server_registrations,
            discovered_resources,
            diagnostics,
        })
    }

    pub fn set_provider_credential_resolver(
        &self,
        provider_id: pi_core::ProviderId,
        resolver: Arc<dyn JsProviderCredentialResolver>,
        available: bool,
    ) {
        self.provider_resolvers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(provider_id.clone(), resolver);
        for provider in &self.custom_providers {
            if provider.id() == provider_id {
                provider.set_available(available);
            }
        }
    }

    pub fn provider_callback_client(&self) -> JsProviderCallbackClient {
        JsProviderCallbackClient {
            lease: Arc::clone(&self.lease),
        }
    }

    pub async fn invoke_provider_oauth_refresh(
        &self,
        callback_id: &str,
        credentials: Value,
    ) -> Result<Value, JsCallbackError> {
        self.provider_callback_client()
            .invoke_oauth_refresh(callback_id, credentials)
            .await
    }

    pub async fn invoke_provider_oauth_get_api_key(
        &self,
        callback_id: &str,
        credentials: Value,
    ) -> Result<String, JsCallbackError> {
        self.provider_callback_client()
            .invoke_oauth_get_api_key(callback_id, credentials)
            .await
    }

    pub async fn invoke_provider_refresh_models(
        &self,
        callback_id: &str,
        payload: Value,
    ) -> Result<Value, JsCallbackError> {
        self.provider_callback_client()
            .invoke_refresh_models(callback_id, payload)
            .await
    }

    pub fn plugins(&self) -> Vec<Arc<dyn Plugin>> {
        self.plugins.clone()
    }

    pub fn provider_plugins(&self) -> Vec<Arc<dyn ProviderPlugin>> {
        self.provider_plugins.clone()
    }

    pub fn provider_registrations(&self) -> &[JsProviderRegistration] {
        &self.provider_registrations
    }

    pub fn mcp_server_registrations(&self) -> &[JsMcpServerRegistration] {
        &self.mcp_server_registrations
    }

    pub fn discovered_resources(&self) -> &JsDiscoveredResources {
        &self.discovered_resources
    }

    pub fn diagnostics(&self) -> &[JsExtensionDiagnostic] {
        &self.diagnostics
    }
}

#[derive(Clone)]
pub struct JsProviderCallbackClient {
    lease: Arc<JsGenerationLease>,
}

impl JsProviderCallbackClient {
    pub async fn invoke_oauth_refresh(
        &self,
        callback_id: &str,
        credentials: Value,
    ) -> Result<Value, JsCallbackError> {
        self.invoke(
            callback_id,
            JsInvocationKind::ProviderOAuth,
            json!({ "operation": "refreshToken", "credentials": credentials }),
        )
        .await
    }

    pub async fn invoke_oauth_get_api_key(
        &self,
        callback_id: &str,
        credentials: Value,
    ) -> Result<String, JsCallbackError> {
        let value = self
            .invoke(
                callback_id,
                JsInvocationKind::ProviderOAuth,
                json!({ "operation": "getApiKey", "credentials": credentials }),
            )
            .await?;
        value
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| JsCallbackError::new("oauth.getApiKey must return a string"))
    }

    pub async fn invoke_refresh_models(
        &self,
        callback_id: &str,
        payload: Value,
    ) -> Result<Value, JsCallbackError> {
        self.invoke(
            callback_id,
            JsInvocationKind::ProviderRefreshModels,
            payload,
        )
        .await
    }

    async fn invoke(
        &self,
        callback_id: &str,
        kind: JsInvocationKind,
        payload: Value,
    ) -> Result<Value, JsCallbackError> {
        self.lease
            .invoke(
                callback_id,
                kind,
                payload,
                pi_plugin::PluginContextEpoch::unavailable()
                    .handle(pi_plugin::PluginContextScope::Base),
                None,
            )
            .await
            .map_err(|error| match error {
                JsInvokeError::Aborted => JsCallbackError::new("provider callback aborted"),
                JsInvokeError::Callback(error) => error,
            })
    }
}

struct HostCallbackDispatcher {
    host: Arc<dyn JsPluginHost>,
}

#[async_trait]
impl JsCallbackDispatcher for HostCallbackDispatcher {
    async fn snapshot_hooks(
        &self,
        generation_id: &str,
        hook: &str,
    ) -> Result<Option<Vec<JsHookSnapshot>>, JsCallbackError> {
        self.host.snapshot_hooks(generation_id, hook).await
    }

    async fn invoke(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
    ) -> Result<Value, JsCallbackError> {
        self.host.invoke(invocation, context).await
    }

    async fn invoke_with_tool_updates(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
        updates: ToolUpdateSink,
    ) -> Result<Value, JsCallbackError> {
        self.host
            .invoke_with_tool_updates(invocation, context, updates)
            .await
    }

    async fn invoke_with_bash_output(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
        output: pi_plugin::BashOutputSink,
    ) -> Result<Value, JsCallbackError> {
        self.host
            .invoke_with_bash_output(invocation, context, output)
            .await
    }

    async fn invoke_provider_stream(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
        sink: JsProviderStreamSink,
    ) -> Result<Value, JsCallbackError> {
        self.host
            .invoke_provider_stream(invocation, context, sink)
            .await
    }

    async fn invoke_hook_batch(
        &self,
        invocation: JsHookBatchInvocation,
        context: PluginContextHandle,
    ) -> Result<JsHookBatchResult, JsCallbackError> {
        self.host.invoke_hook_batch(invocation, context).await
    }

    async fn invoke_context_hook_batch(
        &self,
        invocation: JsContextHookBatchInvocation,
        context: PluginContextHandle,
    ) -> Result<JsContextHookBatchResult, JsCallbackError> {
        self.host
            .invoke_context_hook_batch(invocation, context)
            .await
    }

    async fn invoke_stream_hook_batch(
        &self,
        invocation: JsStreamHookBatchInvocation,
        context: PluginContextHandle,
    ) -> Result<JsHookBatchResult, JsCallbackError> {
        self.host
            .invoke_stream_hook_batch(invocation, context)
            .await
    }

    fn cancel(&self, invocation_id: &str) {
        self.host.cancel(invocation_id);
    }

    fn release_stream(&self, generation_id: &str, stream_id: &str) {
        self.host.release_stream(generation_id, stream_id);
    }

    fn retire_generation(&self, generation_id: &str) {
        self.host.retire_generation(generation_id);
    }
}

const AGENT_HOOKS: &[&str] = &[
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

fn is_batched_agent_observer(name: &str) -> bool {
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
const SESSION_HOOKS: &[&str] = &[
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

fn validate_manifest(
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

struct JsGenerationLease {
    generation_id: String,
    dispatcher: Arc<dyn JsCallbackDispatcher>,
}

enum JsInvokeError {
    Aborted,
    Callback(JsCallbackError),
}

impl JsGenerationLease {
    async fn snapshot_hooks(
        &self,
        hook: &str,
    ) -> Result<Option<Vec<JsHookSnapshot>>, JsCallbackError> {
        self.dispatcher
            .snapshot_hooks(&self.generation_id, hook)
            .await
    }

    async fn invoke(
        &self,
        callback_id: &str,
        kind: JsInvocationKind,
        payload: Value,
        context: PluginContextHandle,
        abort_signal: Option<&AbortSignal>,
    ) -> Result<Value, JsInvokeError> {
        self.invoke_inner(callback_id, kind, payload, context, abort_signal, None)
            .await
    }

    async fn invoke_tool(
        &self,
        callback_id: &str,
        payload: Value,
        context: PluginContextHandle,
        abort_signal: &AbortSignal,
        updates: ToolUpdateSink,
    ) -> Result<Value, JsInvokeError> {
        self.invoke_inner(
            callback_id,
            JsInvocationKind::Tool,
            payload,
            context,
            Some(abort_signal),
            Some(updates),
        )
        .await
    }

    async fn invoke_hook_batch(
        &self,
        hook: &'static str,
        callbacks: Vec<JsHookBatchCallback>,
        event: Value,
        context: PluginContextHandle,
        abort_signal: &AbortSignal,
    ) -> Result<JsHookBatchResult, JsInvokeError> {
        let invocation_id = format!(
            "js-invocation-{}",
            NEXT_JS_INVOCATION_ID.fetch_add(1, Ordering::Relaxed)
        );
        let invocation = JsHookBatchInvocation {
            invocation_id: invocation_id.clone(),
            generation_id: self.generation_id.clone(),
            hook: hook.to_string(),
            callbacks,
            event,
        };
        tokio::select! {
            response = self.dispatcher.invoke_hook_batch(invocation, context) => {
                response.map_err(JsInvokeError::Callback)
            }
            () = abort_signal.wait() => {
                self.dispatcher.cancel(&invocation_id);
                Err(JsInvokeError::Aborted)
            }
        }
    }

    async fn invoke_stream_hook_batch(
        &self,
        callbacks: Arc<[JsHookBatchCallback]>,
        stream_id: String,
        initial_message: Option<AssistantMessage>,
        update: Arc<StreamEvent>,
        context: PluginContextHandle,
        abort_signal: &AbortSignal,
    ) -> Result<JsHookBatchResult, JsInvokeError> {
        let invocation_id = format!(
            "js-invocation-{}",
            NEXT_JS_INVOCATION_ID.fetch_add(1, Ordering::Relaxed)
        );
        let invocation = JsStreamHookBatchInvocation {
            invocation_id: invocation_id.clone(),
            generation_id: self.generation_id.clone(),
            callbacks,
            stream_id,
            initial_message: initial_message.map(Box::new),
            update,
        };
        tokio::select! {
            response = self.dispatcher.invoke_stream_hook_batch(invocation, context) => {
                response.map_err(JsInvokeError::Callback)
            }
            () = abort_signal.wait() => {
                self.dispatcher.cancel(&invocation_id);
                Err(JsInvokeError::Aborted)
            }
        }
    }

    async fn invoke_context_hook_batch(
        &self,
        callbacks: Vec<JsHookBatchCallback>,
        messages: Arc<Vec<Message>>,
        context: PluginContextHandle,
        signal: &AbortSignal,
    ) -> Result<JsContextHookBatchResult, JsInvokeError> {
        let invocation_id = format!(
            "js-invocation-{}",
            NEXT_JS_INVOCATION_ID.fetch_add(1, Ordering::Relaxed)
        );
        let invocation = JsContextHookBatchInvocation {
            invocation_id: invocation_id.clone(),
            generation_id: self.generation_id.clone(),
            callbacks,
            messages,
        };
        tokio::select! {
            result = self.dispatcher.invoke_context_hook_batch(invocation, context) => result.map_err(JsInvokeError::Callback),
            () = signal.wait() => {
                self.dispatcher.cancel(&invocation_id);
                Err(JsInvokeError::Aborted)
            }
        }
    }

    fn release_stream(&self, stream_id: &AssistantStreamId) {
        self.dispatcher
            .release_stream(&self.generation_id, stream_id.as_str());
    }

    async fn invoke_inner(
        &self,
        callback_id: &str,
        kind: JsInvocationKind,
        payload: Value,
        context: PluginContextHandle,
        abort_signal: Option<&AbortSignal>,
        updates: Option<ToolUpdateSink>,
    ) -> Result<Value, JsInvokeError> {
        let invocation_id = format!(
            "js-invocation-{}",
            NEXT_JS_INVOCATION_ID.fetch_add(1, Ordering::Relaxed)
        );
        let invocation = JsInvocation {
            invocation_id: invocation_id.clone(),
            generation_id: self.generation_id.clone(),
            callback_id: callback_id.to_string(),
            kind,
            payload,
        };
        let response = async {
            match updates {
                Some(updates) => {
                    self.dispatcher
                        .invoke_with_tool_updates(invocation, context, updates)
                        .await
                }
                None => self.dispatcher.invoke(invocation, context).await,
            }
        };
        if let Some(signal) = abort_signal {
            tokio::select! {
                response = response => {
                    response.map_err(JsInvokeError::Callback)
                }
                () = signal.wait() => {
                    self.dispatcher.cancel(&invocation_id);
                    Err(JsInvokeError::Aborted)
                }
            }
        } else {
            response.await.map_err(JsInvokeError::Callback)
        }
    }
}

impl Drop for JsGenerationLease {
    fn drop(&mut self) {
        self.dispatcher.retire_generation(&self.generation_id);
    }
}

struct JsPlugin {
    id: PluginId,
    tools: Vec<Arc<JsTool>>,
    commands: Vec<Arc<dyn Command>>,
    hooks: Vec<JsAgentHook>,
    dynamic_hooks: bool,
    context_batch: Arc<JsContextHooks>,
    session_hooks: Vec<JsAgentHook>,
    lease: Arc<JsGenerationLease>,
    active_streams: Mutex<HashMap<RunId, ActiveJsStream>>,
    boundary_snapshots: Mutex<HashMap<u64, Vec<JsAgentHook>>>,
}

struct ActiveJsStream {
    id: AssistantStreamId,
}

#[derive(Clone)]
struct JsAgentHook {
    source_path: Option<String>,
    plugin_id: PluginId,
    name: String,
    callback_id: String,
}

impl JsAgentHook {
    fn failure(&self, hook: &'static str, message: impl Into<String>) -> PluginError {
        PluginError::Hook {
            plugin_id: self.plugin_id.clone(),
            hook,
            source_path: self.source_path.clone(),
            message: message.into(),
        }
    }
}

struct JsContextHooks {
    lease: Arc<JsGenerationLease>,
    dynamic_hooks: bool,
    hooks: HashMap<PluginId, Vec<JsAgentHook>>,
}

#[async_trait]
impl ContextHookBatch for JsContextHooks {
    async fn context(
        &self,
        contexts: Vec<AgentPluginContext>,
        event: ContextEvent,
    ) -> Result<ContextPatch, PluginError> {
        let mut hooks: Vec<(AgentPluginContext, JsAgentHook)> = Vec::new();
        if self.dynamic_hooks {
            let Some(context) = contexts.first() else {
                return Ok(ContextPatch::default());
            };
            let snapshot = self
                .lease
                .snapshot_hooks("context")
                .await
                .map_err(|error| {
                    PluginError::Failure(format!(
                        "cannot snapshot JavaScript context hooks: {error}"
                    ))
                })?
                .unwrap_or_default();
            hooks.extend(snapshot.into_iter().map(|hook| {
                let plugin_id = PluginId::new(hook.plugin_id);
                (
                    context
                        .for_adapter_plugin(plugin_id.clone())
                        .with_diagnostic_source(hook.source_path.clone()),
                    JsAgentHook {
                        source_path: hook.source_path,
                        plugin_id,
                        name: "context".to_string(),
                        callback_id: hook.callback_id,
                    },
                )
            }));
        } else {
            for context in contexts {
                if let Some(callbacks) = self.hooks.get(context.plugin_id()) {
                    hooks.extend(
                        callbacks
                            .iter()
                            .cloned()
                            .map(|hook| (context.clone(), hook)),
                    );
                }
            }
        }
        let mut messages = event.messages;
        let mut changed = false;
        let mut remaining = hooks.as_slice();
        while let Some((context, _)) = remaining.first() {
            if context.signal().is_aborted() {
                break;
            }
            let callbacks = remaining
                .iter()
                .map(|(context, hook)| JsHookBatchCallback {
                    callback_id: hook.callback_id.clone(),
                    context: agent_plugin_context_value(context),
                })
                .collect();
            let visible_messages: Arc<Vec<Message>> = Arc::new(
                messages
                    .iter()
                    .filter(|message| !matches!(message, Message::System(_)))
                    .cloned()
                    .collect(),
            );
            let response = self
                .lease
                .invoke_context_hook_batch(
                    callbacks,
                    Arc::clone(&visible_messages),
                    context.plugin_context_handle(),
                    context.signal(),
                )
                .await;
            let response = match response {
                Ok(response) if response.processed > 0 && response.processed <= remaining.len() => {
                    response
                }
                response => {
                    let message = match response {
                        Ok(_) => "JavaScript context batch returned an invalid processed count"
                            .to_string(),
                        Err(JsInvokeError::Aborted) => {
                            "JavaScript context hook batch was aborted".to_string()
                        }
                        Err(JsInvokeError::Callback(error)) => error.message,
                    };
                    for (context, hook) in remaining {
                        report_agent_hook_error(context, "context", hook, message.clone());
                    }
                    break;
                }
            };
            for error in response.errors {
                if let Some((context, hook)) = remaining[..response.processed]
                    .iter()
                    .find(|(_, hook)| hook.callback_id == error.callback_id)
                {
                    report_agent_hook_error(context, "context", hook, error.message);
                }
            }
            if let Some(replacement) = response.replacement {
                match serde_json::from_value::<Vec<Message>>(replacement.messages) {
                    Ok(replacement) if replacement != *visible_messages => {
                        messages = Arc::new(restore_system_messages(&messages, replacement));
                        changed = true;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        let (context, hook) = &remaining[response.processed - 1];
                        report_agent_hook_error(
                            context,
                            "context",
                            hook,
                            format!("invalid messages result: {error}"),
                        );
                    }
                }
            }
            remaining = &remaining[response.processed..];
        }
        Ok(ContextPatch {
            messages: changed.then(|| Arc::unwrap_or_clone(messages)),
        })
    }
}

fn restore_system_messages(current: &[Message], mut returned: Vec<Message>) -> Vec<Message> {
    let mut head: Option<pi_core::SystemMessage> = None;
    let mut content = Vec::new();
    for message in current {
        let Message::System(message) = message else {
            continue;
        };
        let head = head.get_or_insert_with(|| pi_core::SystemMessage {
            content: Vec::new(),
            sections: Vec::new(),
            tools_added: None,
            tools_removed: None,
            timestamp_ms: message.timestamp_ms,
        });
        let text = message.instruction_text();
        if !text.is_empty() {
            content.push(text);
        }
        for (name, value) in &message.sections {
            if let Some(index) = head.sections.iter().position(|(key, _)| key == name) {
                if value.is_some() {
                    head.sections[index].1.clone_from(value);
                } else {
                    head.sections.remove(index);
                }
            } else if value.is_some() {
                head.sections.push((name.clone(), value.clone()));
            }
        }
    }
    if let Some(mut head) = head {
        let tools = pi_core::SystemMessage::current_tools(current);
        head.tools_added = (!tools.is_empty()).then_some(tools);
        if !content.is_empty() {
            head.content =
                pi_core::SystemMessage::text(content.join("\n\n"), head.timestamp_ms).content;
        }
        returned.insert(0, Message::System(head));
    }
    returned
}

impl JsPlugin {
    fn hook_callbacks<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a JsAgentHook> {
        self.hooks.iter().filter(move |hook| hook.name == name)
    }

    async fn hook_snapshot(&self, name: &'static str) -> Result<Vec<JsAgentHook>, PluginError> {
        if self.dynamic_hooks {
            match self.lease.snapshot_hooks(name).await {
                Ok(Some(snapshot)) => {
                    return Ok(snapshot
                        .into_iter()
                        .map(|hook| JsAgentHook {
                            source_path: hook.source_path,
                            plugin_id: PluginId::new(hook.plugin_id),
                            name: name.to_string(),
                            callback_id: hook.callback_id,
                        })
                        .collect());
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(PluginError::Failure(format!(
                        "cannot snapshot JavaScript {name} hooks: {error}"
                    )));
                }
            }
        }
        Ok(self.hook_callbacks(name).cloned().collect())
    }

    async fn invoke_hook(
        &self,
        name: &'static str,
        hook: &JsAgentHook,
        native_context: PluginContextHandle,
        context: Value,
        event: Value,
        signal: &AbortSignal,
    ) -> Result<Value, PluginError> {
        self.lease
            .invoke(
                &hook.callback_id,
                JsInvocationKind::AgentHook,
                hook_invocation_payload(name, context, event),
                native_context,
                Some(signal),
            )
            .await
            .map_err(|error| {
                hook.failure(
                    name,
                    match error {
                        JsInvokeError::Aborted => "JavaScript hook was aborted".to_string(),
                        JsInvokeError::Callback(error) => error.message,
                    },
                )
            })
    }

    async fn notify_hooks(
        &self,
        name: &'static str,
        context: &AgentPluginContext,
        event: Value,
    ) -> Result<(), PluginError> {
        let hooks = self.hook_snapshot(name).await?;
        if hooks.is_empty() {
            return Ok(());
        }
        let callbacks = hooks
            .iter()
            .map(|hook| {
                let callback_context = context
                    .for_adapter_plugin(hook.plugin_id.clone())
                    .with_diagnostic_source(hook.source_path.clone());
                JsHookBatchCallback {
                    callback_id: hook.callback_id.clone(),
                    context: agent_plugin_context_value(&callback_context),
                }
            })
            .collect();
        let result = self
            .lease
            .invoke_hook_batch(
                name,
                callbacks,
                event,
                context.plugin_context_handle(),
                context.signal(),
            )
            .await;
        match result {
            Ok(result) => {
                for error in result.errors {
                    let Some(hook) = hooks
                        .iter()
                        .find(|hook| hook.callback_id == error.callback_id)
                    else {
                        continue;
                    };
                    report_agent_hook_error(context, name, hook, error.message);
                }
            }
            Err(error) => {
                let message = match error {
                    JsInvokeError::Aborted => "JavaScript hook batch was aborted".to_string(),
                    JsInvokeError::Callback(error) => error.message,
                };
                for hook in &hooks {
                    report_agent_hook_error(context, name, hook, message.clone());
                }
            }
        }
        Ok(())
    }

    async fn notify_stream_hooks(
        &self,
        context: &AgentPluginContext,
        event: MessageUpdateEvent,
    ) -> Result<(), PluginError> {
        const HOOK: &str = "message_update";
        let hooks = self.hook_snapshot(HOOK).await?;
        if hooks.is_empty() {
            if let Some(active_stream) = self
                .active_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(context.run_id())
            {
                self.lease.release_stream(&active_stream.id);
            }
            return Ok(());
        }
        let stream_id = event.stream.id().clone();
        let initial_message = {
            let mut active = self
                .active_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if active
                .get(context.run_id())
                .is_some_and(|active_stream| active_stream.id == stream_id)
            {
                None
            } else {
                active.insert(
                    context.run_id().clone(),
                    ActiveJsStream {
                        id: stream_id.clone(),
                    },
                );
                event.stream.snapshot()
            }
        };
        let callbacks = hooks
            .iter()
            .map(|hook| {
                let callback_context = context
                    .for_adapter_plugin(hook.plugin_id.clone())
                    .with_diagnostic_source(hook.source_path.clone());
                JsHookBatchCallback {
                    callback_id: hook.callback_id.clone(),
                    context: agent_plugin_context_value(&callback_context),
                }
            })
            .collect::<Vec<_>>()
            .into();
        let is_done = matches!(event.update.as_ref(), StreamEvent::Done { .. });
        let result = self
            .lease
            .invoke_stream_hook_batch(
                callbacks,
                stream_id.clone().to_string(),
                initial_message,
                event.update,
                context.plugin_context_handle(),
                context.signal(),
            )
            .await;
        let reset_stream = result.is_err();
        if is_done || reset_stream {
            let mut active = self
                .active_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if active
                .get(context.run_id())
                .is_some_and(|active_stream| active_stream.id == stream_id)
            {
                active.remove(context.run_id());
            }
        }
        if reset_stream {
            self.lease.release_stream(&stream_id);
        }
        match result {
            Ok(result) => {
                for error in result.errors {
                    let Some(hook) = hooks
                        .iter()
                        .find(|hook| hook.callback_id == error.callback_id)
                    else {
                        continue;
                    };
                    report_agent_hook_error(context, HOOK, hook, error.message);
                }
            }
            Err(error) => {
                let message = match error {
                    JsInvokeError::Aborted => {
                        "JavaScript stream hook batch was aborted".to_string()
                    }
                    JsInvokeError::Callback(error) => error.message,
                };
                for hook in &hooks {
                    report_agent_hook_error(context, HOOK, hook, message.clone());
                }
            }
        }
        Ok(())
    }
}

fn report_agent_hook_error(
    context: &AgentPluginContext,
    name: &'static str,
    hook: &JsAgentHook,
    message: impl Into<String>,
) {
    let callback_context = context
        .for_adapter_plugin(hook.plugin_id.clone())
        .with_diagnostic_source(hook.source_path.clone());
    callback_context.report_hook_failure(name, &hook.failure(name, message));
}

fn agent_plugin_context_value(context: &AgentPluginContext) -> Value {
    json!({
        "pluginId": context.plugin_id().as_str(),
        "runId": context.run_id().as_str(),
        "cwd": context.cwd().to_string_lossy(),
        "workspace": context.workspace().spec(),
    })
}

fn input_source(source: InputSource) -> &'static str {
    match source {
        InputSource::Interactive => "interactive",
        InputSource::Rpc => "rpc",
        InputSource::Extension => "extension",
    }
}

fn input_streaming_behavior(behavior: InputStreamingBehavior) -> &'static str {
    match behavior {
        InputStreamingBehavior::Steer => "steer",
        InputStreamingBehavior::FollowUp => "followUp",
    }
}

fn input_images_value(images: &[ImageContent]) -> Value {
    Value::Array(
        images
            .iter()
            .map(|image| {
                json!({
                    "type": "image",
                    "data": image.data,
                    "mimeType": image.mime_type,
                })
            })
            .collect(),
    )
}

fn parse_input_images(value: &Value) -> Result<Vec<ImageContent>, String> {
    let blocks = serde_json::from_value::<Vec<ContentBlock>>(value.clone())
        .map_err(|error| format!("invalid input images result: {error}"))?;
    blocks
        .into_iter()
        .map(|block| match block {
            ContentBlock::Image(image) => Ok(image),
            _ => Err("input images result may only contain image blocks".to_string()),
        })
        .collect()
}

fn pi_prompt_input(messages: &[Message]) -> (String, Vec<ContentBlock>) {
    let Some(user) = messages.iter().rev().find_map(|message| match message {
        Message::User(user) => Some(user),
        Message::System(_)
        | Message::Assistant(_)
        | Message::ToolResult(_)
        | Message::Custom(_) => None,
    }) else {
        return (String::new(), Vec::new());
    };

    let mut prompt = String::new();
    let mut images = Vec::new();
    for block in &user.content {
        match block {
            ContentBlock::Text(text) => prompt.push_str(&text.text),
            ContentBlock::Image(_) => images.push(block.clone()),
            ContentBlock::Thinking(_) | ContentBlock::ToolCall(_) => {}
        }
    }
    (prompt, images)
}

fn before_agent_start_message(value: &Value) -> Result<Message, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "message must be an object".to_string())?;
    let custom_type = object
        .get("customType")
        .and_then(Value::as_str)
        .ok_or_else(|| "message.customType must be a string".to_string())?
        .to_string();
    let content = match object.get("content") {
        None | Some(Value::Null) => CustomMessageContent::default(),
        Some(Value::String(text)) => CustomMessageContent::Text(text.clone()),
        Some(Value::Array(_)) => {
            let blocks: Vec<ContentBlock> = serde_json::from_value(
                object
                    .get("content")
                    .expect("matched message content")
                    .clone(),
            )
            .map_err(|error| format!("message.content is invalid: {error}"))?;
            if blocks
                .iter()
                .any(|block| !matches!(block, ContentBlock::Text(_) | ContentBlock::Image(_)))
            {
                return Err("message.content only supports text and image blocks".to_string());
            }
            CustomMessageContent::Blocks(blocks)
        }
        Some(_) => {
            return Err("message.content must be a string, an array, null, or omitted".to_string());
        }
    };
    let display = match object.get("display") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(display)) => *display,
        Some(_) => return Err("message.display must be a boolean".to_string()),
    };
    Ok(Message::custom(CustomMessage {
        custom_type,
        content,
        display,
        details: object.get("details").map(raw_from_value).transpose()?,
        timestamp_ms: now_ms(),
    }))
}

fn message_end_replacement(value: &Value) -> Result<Message, String> {
    let mut value = value.clone();
    let object = value
        .as_object_mut()
        .ok_or_else(|| "message_end replacement must be an object".to_string())?;
    if matches!(
        object.get("role").and_then(Value::as_str),
        Some("user" | "assistant" | "toolResult" | "custom")
    ) && object.get("content").is_none_or(Value::is_null)
    {
        object.insert("content".to_string(), Value::Array(Vec::new()));
    }
    serde_json::from_value(value)
        .map_err(|error| format!("invalid message_end replacement: {error}"))
}

fn same_message_role(left: &Message, right: &Message) -> bool {
    matches!(
        (left, right),
        (Message::System(_), Message::System(_))
            | (Message::User(_), Message::User(_))
            | (Message::Assistant(_), Message::Assistant(_))
            | (Message::ToolResult(_), Message::ToolResult(_))
            | (Message::Custom(_), Message::Custom(_))
    )
}

#[async_trait]
impl Plugin for JsPlugin {
    type Options = ();

    fn id(&self) -> PluginId {
        self.id.clone()
    }

    fn session_hook_interests(&self) -> pi_plugin::SessionHookInterests {
        let hooks: Vec<_> = if self.dynamic_hooks {
            SESSION_HOOKS
                .iter()
                .map(|name| {
                    pi_plugin::SessionHook::from_name(name)
                        .expect("validated JavaScript session hook must have a core route")
                })
                .collect()
        } else {
            self.session_hooks
                .iter()
                .map(|hook| {
                    pi_plugin::SessionHook::from_name(&hook.name).expect("validated session hook")
                })
                .collect()
        };
        pi_plugin::SessionHookInterests::from_hooks(&hooks)
    }

    fn hook_interests(&self) -> AgentHookInterests {
        let mut hooks: Vec<_> = if self.dynamic_hooks {
            AGENT_HOOKS
                .iter()
                .map(|name| {
                    AgentHook::from_name(name)
                        .expect("validated JavaScript agent hook must have a core route")
                })
                .collect()
        } else {
            self.hooks
                .iter()
                .map(|hook| {
                    AgentHook::from_name(&hook.name)
                        .expect("validated JavaScript agent hook must have a core route")
                })
                .collect()
        };
        if hooks.contains(&AgentHook::MessageUpdate) && !hooks.contains(&AgentHook::MessageEnd) {
            hooks.push(AgentHook::MessageEnd);
        }
        AgentHookInterests::from_hooks(&hooks)
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        for tool in &self.tools {
            context.register_tool_with_discovery(
                tool.clone(),
                pi_plugin::ToolDiscovery {
                    namespace: tool.namespace.clone(),
                    ..Default::default()
                },
            )?;
        }
        for command in &self.commands {
            context.register_command(Arc::clone(command))?;
        }
        Ok(())
    }

    async fn input(
        &self,
        context: InputContext,
        event: InputEvent,
    ) -> Result<InputPatch, PluginError> {
        let original = event.clone();
        let mut text = event.text;
        let mut images = event.images;
        let hooks = self.hook_snapshot("input").await?;
        for hook in &hooks {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let context_value = json!({
                "pluginId": callback_context.plugin_id().as_str(),
                "cwd": callback_context.cwd().to_string_lossy(),
                "workspace": callback_context.workspace().spec(),
            });
            let mut event_value = json!({
                "type": "input",
                "text": text,
                "source": input_source(event.source),
            });
            if let Some(current_images) = &images {
                event_value
                    .as_object_mut()
                    .expect("input event is an object")
                    .insert("images".to_string(), input_images_value(current_images));
            }
            if let Some(behavior) = event.streaming_behavior {
                event_value
                    .as_object_mut()
                    .expect("input event is an object")
                    .insert(
                        "streamingBehavior".to_string(),
                        Value::String(input_streaming_behavior(behavior).to_string()),
                    );
            }
            let result = match self
                .invoke_hook(
                    "input",
                    hook,
                    callback_context.plugin_context_handle(),
                    context_value,
                    event_value,
                    callback_context.signal(),
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    callback_context.report_hook_failure("input", &error);
                    continue;
                }
            };
            match result.get("action").and_then(Value::as_str) {
                None | Some("continue") => {}
                Some("handled") => return Ok(InputPatch::Handled),
                Some("transform") => {
                    let Some(next_text) = result.get("text").and_then(Value::as_str) else {
                        callback_context
                            .report_hook_error("input", "transform result is missing text");
                        continue;
                    };
                    let next_images = match result.get("images") {
                        Some(value) if !value.is_null() => match parse_input_images(value) {
                            Ok(images) => Some(images),
                            Err(error) => {
                                callback_context.report_hook_error("input", error);
                                continue;
                            }
                        },
                        _ => images.clone(),
                    };
                    text = next_text.to_string();
                    images = next_images;
                }
                Some(action) => {
                    callback_context
                        .report_hook_error("input", format!("invalid input action: {action}"));
                }
            }
        }
        Ok(if text == original.text && images == original.images {
            InputPatch::Continue
        } else {
            InputPatch::Transform { text, images }
        })
    }

    async fn before_agent_start(
        &self,
        context: AgentPluginContext,
        event: BeforeAgentStartEvent,
    ) -> Result<BeforeAgentStartPatch, PluginError> {
        let original_system_prompt = event.system_prompt;
        let mut system_prompt = original_system_prompt.clone();
        let mut prompt_state = event.prompt_state;
        let mut messages = Vec::new();
        let (prompt, images) = pi_prompt_input(&event.input_messages);
        let plugin_context = context.plugin_context_handle();
        let mut system_prompt_options = prompt_state
            .as_ref()
            .map(|state| state.options().clone())
            .unwrap_or_else(|| {
                plugin_context
                    .access_for_adapter()
                    .and_then(|access| access.system_prompt_options(PluginContextScope::Command))
                    .unwrap_or_else(|_| {
                        raw_from_value(&json!({ "cwd": context.cwd() }))
                            .expect("fallback prompt options are valid JSON")
                    })
            });
        let hooks = self.hook_snapshot("before_agent_start").await?;
        for hook in &hooks {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let mut event_value = json!({
                "type": "before_agent_start",
                "prompt": prompt,
                "systemPrompt": system_prompt,
                "systemPromptOptions": system_prompt_options,
                "supportsSystemPromptOptions": prompt_state.is_some(),
                "inputMessages": event.input_messages,
                "activeTools": prompt_state.as_ref().map(|state| state.active_tools()).unwrap_or(&event.active_tools),
                "providerId": event.provider_id.as_str(),
                "modelId": event.model_id.as_str(),
            });
            if !images.is_empty() {
                event_value
                    .as_object_mut()
                    .expect("before_agent_start event is an object")
                    .insert("images".to_string(), json!(images));
            }
            let result = match self
                .invoke_hook(
                    "before_agent_start",
                    hook,
                    callback_context.plugin_context_handle(),
                    agent_plugin_context_value(&callback_context),
                    event_value,
                    callback_context.signal(),
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    callback_context.report_hook_failure("before_agent_start", &error);
                    continue;
                }
            };
            if let Some(options) = result.get("__systemPromptOptions")
                && let Some(state) = &prompt_state
            {
                match raw_from_value(options).and_then(|options| state.with_options(options)) {
                    Ok(state) => {
                        system_prompt = state.text().to_string();
                        system_prompt_options = state.options().clone();
                        prompt_state = Some(state);
                    }
                    Err(error) => callback_context.report_hook_error("before_agent_start", error),
                }
            }
            if let Some(error) = result.get("__promptError").and_then(Value::as_str) {
                callback_context.report_hook_error("before_agent_start", error.to_string());
            }
            if let Some(replacement) = result.get("systemPrompt").and_then(Value::as_str) {
                system_prompt = replacement.to_string();
                if let Some(state) = prompt_state.take() {
                    let state = state.with_text(system_prompt.clone());
                    system_prompt_options = state.options().clone();
                    prompt_state = Some(state);
                }
            }
            if let Some(message) = result.get("message") {
                match before_agent_start_message(message) {
                    Ok(message) => messages.push(message),
                    Err(error) => {
                        callback_context.report_hook_error("before_agent_start", error);
                    }
                }
            }
        }
        Ok(BeforeAgentStartPatch {
            prompt_contributions: Vec::new(),
            system_prompt: (prompt_state.is_none() && system_prompt != original_system_prompt)
                .then_some(system_prompt),
            prompt_state,
            messages,
        })
    }

    async fn agent_start(
        &self,
        context: AgentPluginContext,
        _event: AgentStartEvent,
    ) -> Result<(), PluginError> {
        self.notify_hooks("agent_start", &context, json!({ "type": "agent_start" }))
            .await
    }

    async fn agent_end(
        &self,
        context: AgentPluginContext,
        event: AgentEndEvent,
    ) -> Result<(), PluginError> {
        self.notify_hooks(
            "agent_end",
            &context,
            json!({ "type": "agent_end", "messages": event.messages }),
        )
        .await
    }

    async fn agent_settled(
        &self,
        context: AgentPluginContext,
        event: AgentSettledEvent,
    ) -> Result<(), PluginError> {
        self.notify_hooks(
            "agent_settled",
            &context,
            json!({ "type": "agent_settled", "aborted": event.aborted }),
        )
        .await
    }

    async fn turn_start(
        &self,
        context: AgentPluginContext,
        event: TurnStartEvent,
    ) -> Result<(), PluginError> {
        self.notify_hooks(
            "turn_start",
            &context,
            json!({
                "type": "turn_start",
                "turnIndex": event.turn_index,
                "timestamp": event.timestamp_ms,
            }),
        )
        .await
    }

    async fn turn_end(
        &self,
        context: AgentPluginContext,
        event: TurnEndEvent,
    ) -> Result<pi_plugin::BoundaryResult, PluginError> {
        // Standalone Agents have observer semantics and no session entry transaction.
        self.notify_hooks("turn_end", &context, json!({ "type": "turn_end", "turnIndex": event.turn_index, "message": event.message, "toolResults": event.tool_results })).await?;
        Ok(pi_plugin::BoundaryResult::default())
    }

    async fn boundary_hook_count(
        &self,
        _context: AgentPluginContext,
        hook: pi_plugin::AgentHook,
        dispatch_id: u64,
    ) -> Result<usize, PluginError> {
        let hooks = self.hook_snapshot(hook.as_str()).await?;
        let count = hooks.len();
        self.boundary_snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(dispatch_id, hooks);
        Ok(count)
    }

    async fn boundary_hook(
        &self,
        context: AgentPluginContext,
        event: pi_plugin::SessionBoundaryEvent,
        dispatch_id: u64,
        index: usize,
    ) -> Result<pi_plugin::BoundaryResult, PluginError> {
        let name = match &event {
            pi_plugin::SessionBoundaryEvent::TurnEnd(_) => "turn_end",
            pi_plugin::SessionBoundaryEvent::BeforeSettle(_) => "agent_before_settle",
        };
        let hook = self
            .boundary_snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&dispatch_id)
            .and_then(|hooks| hooks.get(index))
            .cloned();
        let Some(hook) = hook else {
            return Ok(pi_plugin::BoundaryResult::default());
        };
        let mut payload = match &event {
            pi_plugin::SessionBoundaryEvent::TurnEnd(turn) => {
                serialize_json_value(&BoundaryTurnEventRef {
                    state: event.state(),
                    event_type: "turn_end",
                    turn_index: turn.turn_index,
                    message: &turn.message,
                    tool_results: &turn.tool_results,
                    message_entry_id: &turn.message_entry_id,
                    tool_result_entry_ids: &turn.tool_result_entry_ids,
                })
            }
            pi_plugin::SessionBoundaryEvent::BeforeSettle(_) => {
                serialize_json_value(&BoundaryBeforeSettleEventRef {
                    state: event.state(),
                    event_type: "agent_before_settle",
                })
            }
        }
        .map_err(|error| hook.failure(name, format!("invalid {name} event payload: {error}")))?;
        // Native contracts retain typed v4 records; only the JS adapter projects Pi's wire view.
        if let Some(entries) = payload["context"]["contextEntries"].as_array_mut() {
            for entry in entries {
                if let Some(source) = entry["sourceEntry"].as_object_mut() {
                    source.remove("seq");
                    if source.get("type").and_then(Value::as_str) == Some("compaction") {
                        let first = source.get("firstKeptEntryId").cloned().unwrap_or_else(|| {
                            source
                                .get("retainedEntryIds")
                                .and_then(Value::as_array)
                                .and_then(|ids| ids.first())
                                .cloned()
                                .unwrap_or(Value::Null)
                        });
                        source.remove("retainedTail");
                        source.remove("retainedEntryIds");
                        source.insert("firstKeptEntryId".into(), first);
                    }
                }
            }
        }
        let context = context
            .for_adapter_plugin(hook.plugin_id.clone())
            .with_diagnostic_source(hook.source_path.clone());
        let mut result = self
            .invoke_hook(
                name,
                &hook,
                context.plugin_context_handle(),
                agent_plugin_context_value(&context),
                payload,
                context.signal(),
            )
            .await?;
        if let Some(error) = result.get("__boundaryError").and_then(Value::as_str) {
            context.report_hook_error(name, error.to_string());
        }
        if result.is_null() {
            return Ok(pi_plugin::BoundaryResult::default());
        }
        let encoded_result = serde_json::to_vec(&result)
            .map_err(|error| hook.failure(name, format!("invalid {name} result: {error}")))?;
        if result
            .get("entries")
            .is_some_and(|entries| !entries.is_array())
        {
            context.report_hook_error(name, "boundary entries must be an array");
            let continue_run = result.get("continue").and_then(Value::as_bool);
            let entries = result
                .as_object_mut()
                .and_then(|result| result.remove("entries"))
                .expect("checked boundary entries field");
            return Ok(pi_plugin::BoundaryResult {
                entries: Some(vec![pi_plugin::SessionBoundaryDraft::invalid(
                    raw_from_value(&entries).map_err(|error| hook.failure(name, error))?,
                )]),
                continue_run,
            });
        }
        deserialize_json(&encoded_result)
            .map_err(|error| hook.failure(name, format!("invalid {name} result: {error}")))
    }

    fn boundary_hook_finished(&self, dispatch_id: u64) {
        self.boundary_snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&dispatch_id);
    }

    async fn message_start(
        &self,
        context: AgentPluginContext,
        event: MessageStartEvent,
    ) -> Result<(), PluginError> {
        self.notify_hooks(
            "message_start",
            &context,
            json!({ "type": "message_start", "message": event.message }),
        )
        .await
    }

    async fn message_update(
        &self,
        context: AgentPluginContext,
        event: MessageUpdateEvent,
    ) -> Result<(), PluginError> {
        self.notify_stream_hooks(&context, event).await
    }

    async fn message_end(
        &self,
        context: AgentPluginContext,
        event: MessageEndEvent,
    ) -> Result<MessageEndPatch, PluginError> {
        if let Some(active_stream) = self
            .active_streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(context.run_id())
        {
            self.lease.release_stream(&active_stream.id);
        }
        let original = event.message;
        let mut message = original.clone();
        let hooks = self.hook_snapshot("message_end").await?;
        for hook in &hooks {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let result = match self
                .invoke_hook(
                    "message_end",
                    hook,
                    callback_context.plugin_context_handle(),
                    agent_plugin_context_value(&callback_context),
                    json!({ "type": "message_end", "message": message }),
                    callback_context.signal(),
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    callback_context.report_hook_failure("message_end", &error);
                    continue;
                }
            };
            let Some(replacement) = result.get("message") else {
                continue;
            };
            let replacement = match message_end_replacement(replacement) {
                Ok(replacement) => replacement,
                Err(error) => {
                    callback_context.report_hook_error("message_end", error);
                    continue;
                }
            };
            if same_message_role(&message, &replacement) {
                message = replacement;
            } else {
                callback_context.report_hook_error(
                    "message_end",
                    "message_end handlers must return a message with the same role",
                );
            }
        }
        Ok(MessageEndPatch {
            message: (message != original).then_some(message),
        })
    }

    async fn tool_execution_start(
        &self,
        context: AgentPluginContext,
        event: ToolExecutionStartEvent,
    ) -> Result<(), PluginError> {
        self.notify_hooks(
            "tool_execution_start",
            &context,
            json!({
                "type": "tool_execution_start",
                "toolCallId": event.tool_call_id.as_str(),
                "toolName": event.tool_name,
                "args": event.args,
            }),
        )
        .await
    }

    async fn tool_execution_update(
        &self,
        context: AgentPluginContext,
        event: ToolExecutionUpdateEvent,
    ) -> Result<(), PluginError> {
        self.notify_hooks(
            "tool_execution_update",
            &context,
            json!({
                "type": "tool_execution_update",
                "toolCallId": event.tool_call_id.as_str(),
                "toolName": event.tool_name,
                "args": event.args,
                "partialResult": tool_result_value(&event.partial_result),
            }),
        )
        .await
    }

    async fn tool_execution_end(
        &self,
        context: AgentPluginContext,
        event: ToolExecutionEndEvent,
    ) -> Result<(), PluginError> {
        let mut payload = json!({
            "type": "tool_execution_end",
            "toolCallId": event.tool_call_id.as_str(),
            "toolName": event.tool_name,
            "result": tool_result_value(&event.result),
            "isError": event.is_error,
        });
        if let Some(duration) = event.duration_ms {
            payload["durationMs"] = json!(duration);
        }
        self.notify_hooks("tool_execution_end", &context, payload)
            .await
    }

    fn context_hook_batch(&self) -> Option<&dyn ContextHookBatch> {
        Some(self.context_batch.as_ref())
    }

    async fn context(
        &self,
        context: AgentPluginContext,
        event: ContextEvent,
    ) -> Result<ContextPatch, PluginError> {
        self.context_batch.context(vec![context], event).await
    }

    async fn tool_call(
        &self,
        context: AgentPluginContext,
        event: ToolCallEvent,
    ) -> Result<ToolCallPatch, PluginError> {
        let original_arguments = event.validated_args;
        let mut arguments = original_arguments.clone();
        let hooks = self.hook_snapshot("tool_call").await?;
        for hook in &hooks {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let result = self
                .invoke_hook(
                    "tool_call",
                    hook,
                    callback_context.plugin_context_handle(),
                    agent_plugin_context_value(&callback_context),
                    json!({
                        "type": "tool_call",
                        "toolCallId": event.tool_call.id.as_str(),
                        "toolName": event.tool_call.name,
                        "input": arguments,
                    }),
                    callback_context.signal(),
                )
                .await?;
            if let Some(input) = result.get("input") {
                arguments =
                    raw_from_value(input).map_err(|error| hook.failure("tool_call", error))?;
            }
            if result.get("block").and_then(Value::as_bool) == Some(true) {
                return Ok(ToolCallPatch {
                    arguments: Some(arguments),
                    block: Some(pi_plugin::ToolCallBlock {
                        reason: result
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("blocked by JavaScript extension")
                            .to_string(),
                        terminate: result
                            .get("terminate")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    }),
                });
            }
        }
        Ok(ToolCallPatch {
            arguments: (arguments.get() != original_arguments.get()).then_some(arguments),
            block: None,
        })
    }

    async fn tool_result(
        &self,
        context: AgentPluginContext,
        event: ToolResultEvent,
    ) -> Result<ToolResultPatch, PluginError> {
        let mut result = event.result;
        let mut aggregate = JsToolResultPatch::default();
        let hooks = self.hook_snapshot("tool_result").await?;
        for hook in &hooks {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let patch = match self
                .invoke_hook(
                    "tool_result",
                    hook,
                    callback_context.plugin_context_handle(),
                    agent_plugin_context_value(&callback_context),
                    {
                        let mut payload = json!({
                            "type": "tool_result",
                            "toolCallId": event.tool_call.id.as_str(),
                            "toolName": event.tool_call.name,
                            "input": event.validated_args,
                            "content": result.content,
                            "structuredContent": result.structured_content,
                            "details": result.details,
                            "usage": result.usage,
                            "addedToolNames": result.added_tool_names,
                            "isError": result.is_error,
                        });
                        if result.structured_content.is_none() {
                            payload
                                .as_object_mut()
                                .expect("event object")
                                .remove("structuredContent");
                        }
                        payload
                    },
                    callback_context.signal(),
                )
                .await
            {
                Ok(patch) => patch,
                Err(error) => {
                    callback_context.report_hook_failure("tool_result", &error);
                    continue;
                }
            };
            let parsed = match serde_json::from_value::<JsToolResultPatch>(patch) {
                Ok(parsed) => parsed,
                Err(error) => {
                    callback_context.report_hook_error(
                        "tool_result",
                        format!("invalid tool result patch: {error}"),
                    );
                    continue;
                }
            };
            parsed.clone().into_core().apply(&mut result);
            aggregate.merge(&parsed);
        }
        Ok(aggregate.into_core())
    }

    async fn session_start(
        &self,
        context: &SessionPluginContext,
        event: &SessionStartEvent,
    ) -> Result<(), PluginError> {
        self.session_notify(
            "session_start",
            context,
            json!({
                "type": "session_start",
                "reason": session_start_reason(event.reason),
                "previousSessionFile": event.previous_session_file,
            }),
        )
        .await
    }

    async fn session_info_changed(
        &self,
        context: &SessionPluginContext,
        event: &SessionInfoChangedEvent,
    ) -> Result<(), PluginError> {
        self.session_notify(
            "session_info_changed",
            context,
            json!({ "type": "session_info_changed", "name": event.name }),
        )
        .await
    }

    async fn model_select(
        &self,
        context: &SessionPluginContext,
        event: &pi_plugin::ModelSelectEvent,
    ) -> Result<(), PluginError> {
        let mut wire = json!({"type":"model_select", "model":event.model, "source":event.source});
        if let Some(previous) = &event.previous_model {
            wire["previousModel"] = json!(previous);
        }
        self.session_notify("model_select", context, wire).await
    }

    async fn thinking_level_select(
        &self,
        context: &SessionPluginContext,
        event: &pi_plugin::ThinkingLevelSelectEvent,
    ) -> Result<(), PluginError> {
        self.session_notify("thinking_level_select", context, json!({
            "type":"thinking_level_select", "level":event.level, "previousLevel":event.previous_level,
        })).await
    }

    async fn user_bash(
        &self,
        context: &SessionPluginContext,
        event: &pi_plugin::UserBashEvent,
    ) -> Result<Option<pi_plugin::UserBashOverride>, PluginError> {
        for hook in self.session_hook_snapshot("user_bash").await? {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let result = self.lease.invoke(
                &hook.callback_id,
                JsInvocationKind::SessionHook,
                json!({"hook":"user_bash", "context":session_context_value(&callback_context), "event": {
                    "type":"user_bash", "command":event.command,
                    "excludeFromContext":event.exclude_from_context, "cwd":event.cwd,
                }}),
                callback_context.plugin_context_handle(),
                Some(&event.signal),
            ).await.map_err(|error| hook.failure("user_bash", match error {
                JsInvokeError::Aborted => "JavaScript user bash hook was aborted".into(),
                JsInvokeError::Callback(error) => error.message,
            }))?;
            if result.is_null() {
                continue;
            }
            let result: JsUserBashOverride = serde_json::from_value(result).map_err(|error| {
                hook.failure(
                    "user_bash",
                    invalid_session_result(error).diagnostic_message(),
                )
            })?;
            return Ok(Some(match result {
                JsUserBashOverride::Result { result } => {
                    pi_plugin::UserBashOverride::Result(result)
                }
                JsUserBashOverride::Operations {
                    operations_callback_id,
                } => pi_plugin::UserBashOverride::Operations(Arc::new(JsUserBashOperations {
                    callback_id: operations_callback_id,
                    lease: self.lease.clone(),
                    context: callback_context.plugin_context_handle(),
                })),
            }));
        }
        Ok(None)
    }

    async fn session_before_switch(
        &self,
        context: &SessionPluginContext,
        event: &SessionBeforeSwitchEvent,
    ) -> Result<Option<SessionBeforeSwitchResult>, PluginError> {
        let result = self
            .session_invoke(
                "session_before_switch",
                context,
                json!({
                    "type": "session_before_switch",
                    "reason": session_switch_reason(event.reason),
                    "targetSessionFile": event.target_session_file,
                }),
                None,
                true,
            )
            .await?;
        if result.is_null() {
            return Ok(None);
        }
        let result = serde_json::from_value::<JsSessionBeforeSwitchResult>(result)
            .map_err(invalid_session_result)?;
        Ok(Some(SessionBeforeSwitchResult {
            cancel: result.cancel,
        }))
    }

    async fn session_before_fork(
        &self,
        context: &SessionPluginContext,
        event: &SessionBeforeForkEvent,
    ) -> Result<Option<SessionBeforeForkResult>, PluginError> {
        let result = self
            .session_invoke(
                "session_before_fork",
                context,
                json!({
                    "type": "session_before_fork",
                    "entryId": event.entry_id,
                    "position": session_fork_position(event.position),
                }),
                None,
                true,
            )
            .await?;
        if result.is_null() {
            return Ok(None);
        }
        let result = serde_json::from_value::<JsSessionBeforeForkResult>(result)
            .map_err(invalid_session_result)?;
        Ok(Some(SessionBeforeForkResult {
            cancel: result.cancel,
            skip_conversation_restore: result.skip_conversation_restore,
        }))
    }

    async fn session_before_compact(
        &self,
        context: &SessionPluginContext,
        event: &SessionBeforeCompactEvent,
    ) -> Result<Option<SessionBeforeCompactResult>, PluginError> {
        let preparation = &event.preparation;
        let event_value = serialize_json_value(&JsSessionBeforeCompactEventRef {
            event_type: "session_before_compact",
            preparation: JsCompactionPreparationRef {
                first_kept_entry_id: preparation.first_kept_entry_id.as_deref(),
                messages_to_summarize: &preparation.messages_to_summarize,
                turn_prefix_messages: &preparation.turn_prefix_messages,
                retained_tail: &preparation.retained_tail,
                is_split_turn: preparation.is_split_turn,
                tokens_before: preparation.tokens_before,
                previous_summary: preparation.previous_summary.as_deref(),
                file_operations: JsFileOperationsRef {
                    read: sorted_strings(&preparation.file_ops.read),
                    written: sorted_strings(&preparation.file_ops.written),
                    edited: sorted_strings(&preparation.file_ops.edited),
                },
                settings: &preparation.settings,
            },
            branch_entries: &event.branch_entries,
            custom_instructions: event.custom_instructions.as_deref(),
            reason: event.reason,
            will_retry: event.will_retry,
        })
        .map_err(invalid_session_result)?;
        let result = self
            .session_invoke(
                "session_before_compact",
                context,
                event_value,
                Some(&event.signal),
                true,
            )
            .await?;
        if result.is_null() {
            return Ok(None);
        }
        let result = serde_json::from_value::<JsSessionBeforeCompactResult>(result)
            .map_err(invalid_session_result)?;
        let compaction = result
            .compaction
            .map(|compaction| -> Result<CompactionEntry, PluginError> {
                Ok(CompactionEntry {
                    first_kept_entry_id: compaction.first_kept_entry_id,
                    from_hook: None,
                    system_message: None,
                    retained_entry_ids: Vec::new(),
                    summary: compaction.summary,
                    retained_tail: preparation.retained_tail.clone(),
                    tokens_before: compaction.tokens_before,
                    details: compaction
                        .details
                        .as_ref()
                        .map(raw_from_value)
                        .transpose()
                        .map_err(PluginError::Failure)?,
                    usage: compaction.usage,
                })
            })
            .transpose()?;
        Ok(Some(SessionBeforeCompactResult {
            cancel: result.cancel,
            compaction,
        }))
    }

    async fn session_compact(
        &self,
        context: &SessionPluginContext,
        event: &SessionCompactEvent,
    ) -> Result<(), PluginError> {
        self.session_notify(
            "session_compact",
            context,
            json!({
                "type": "session_compact",
                "compactionEntry": event.compaction_entry,
                "fromExtension": event.from_extension,
                "reason": event.reason,
                "willRetry": event.will_retry,
            }),
        )
        .await
    }

    async fn session_compact_failed(
        &self,
        context: &SessionPluginContext,
        event: &SessionCompactFailedEvent,
    ) -> Result<(), PluginError> {
        self.session_notify(
            "session_compact_failed",
            context,
            json!({
                "type": "session_compact_failed",
                "reason": event.reason,
                "errorMessage": event.error_message,
                "aborted": event.aborted,
                "willRetry": event.will_retry,
                "fromExtension": event.from_extension,
            }),
        )
        .await
    }

    async fn session_shutdown(
        &self,
        context: &SessionPluginContext,
        event: &SessionShutdownEvent,
    ) -> Result<(), PluginError> {
        self.session_notify(
            "session_shutdown",
            context,
            json!({
                "type": "session_shutdown",
                "reason": session_shutdown_reason(event.reason),
                "targetSessionFile": event.target_session_file,
            }),
        )
        .await
    }

    async fn session_before_tree(
        &self,
        context: &SessionPluginContext,
        event: &SessionBeforeTreeEvent,
    ) -> Result<Option<SessionBeforeTreeResult>, PluginError> {
        let preparation = &event.preparation;
        let event_value = serialize_json_value(&JsSessionBeforeTreeEventRef {
            event_type: "session_before_tree",
            preparation: JsTreePreparationRef {
                target_id: preparation.target_id.as_deref(),
                old_leaf_id: preparation.old_leaf_id.as_deref(),
                common_ancestor_id: preparation.common_ancestor_id.as_deref(),
                entries_to_summarize: &preparation.entries_to_summarize,
                user_wants_summary: preparation.user_wants_summary,
                custom_instructions: preparation.custom_instructions.as_deref(),
                replace_instructions: preparation.replace_instructions,
                label: preparation.label.as_deref(),
            },
        })
        .map_err(invalid_session_result)?;
        let result = self
            .session_invoke(
                "session_before_tree",
                context,
                event_value,
                Some(&event.signal),
                true,
            )
            .await?;
        if result.is_null() {
            return Ok(None);
        }
        let result = serde_json::from_value::<JsSessionBeforeTreeResult>(result)
            .map_err(invalid_session_result)?;
        let summary = result
            .summary
            .map(|summary| -> Result<SessionTreeSummary, PluginError> {
                Ok(SessionTreeSummary {
                    summary: summary.summary,
                    details: summary
                        .details
                        .as_ref()
                        .map(raw_from_value)
                        .transpose()
                        .map_err(PluginError::Failure)?,
                    usage: summary.usage,
                })
            })
            .transpose()?;
        Ok(Some(SessionBeforeTreeResult {
            cancel: result.cancel,
            summary,
            custom_instructions: result.custom_instructions,
            replace_instructions: result.replace_instructions,
            label: result.label,
        }))
    }

    async fn session_tree(
        &self,
        context: &SessionPluginContext,
        event: &SessionTreeEvent,
    ) -> Result<(), PluginError> {
        self.session_notify(
            "session_tree",
            context,
            json!({
                "type": "session_tree",
                "newLeafId": event.new_leaf_id,
                "oldLeafId": event.old_leaf_id,
                "summaryEntry": event.summary_entry,
                "fromExtension": event.from_extension,
            }),
        )
        .await
    }
}

fn tool_result_value(result: &ToolResult) -> Value {
    json!({
        "content": result.content,
        "structuredContent": result.structured_content,
        "details": result.details,
        "usage": result.usage,
        "addedToolNames": result.added_tool_names,
        "isError": result.is_error,
        "terminate": result.terminate,
    })
}

struct JsCommand {
    callback_id: String,
    spec: CommandSpec,
    source_info: Option<pi_plugin::CommandSourceInfo>,
    lease: Arc<JsGenerationLease>,
}

impl JsCommand {
    fn new(manifest: JsCommandManifest, lease: Arc<JsGenerationLease>) -> Self {
        Self {
            callback_id: manifest.callback_id,
            source_info: manifest.source_info,
            spec: CommandSpec {
                name: manifest.invocation_name,
                description: manifest.description,
                argument_hint: manifest.argument_hint,
            },
            lease,
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
enum JsCommandOutcome {
    Handled,
    Transform { text: String },
}

#[async_trait]
impl Command for JsCommand {
    fn spec(&self) -> CommandSpec {
        self.spec.clone()
    }

    fn metadata(&self) -> Option<pi_plugin::CommandMetadata> {
        self.source_info
            .clone()
            .map(|source_info| pi_plugin::CommandMetadata {
                source: pi_plugin::CommandSource::Extension,
                source_info,
            })
    }

    async fn execute(
        &self,
        context: CommandContext,
        arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        let result = self
            .lease
            .invoke(
                &self.callback_id,
                JsInvocationKind::Command,
                json!({
                    "context": { "cwd": context.cwd().to_string_lossy(), "workspace": context.workspace().spec() },
                    "arguments": arguments,
                }),
                context.plugin_context_handle(),
                Some(context.signal()),
            )
            .await
            .map_err(|error| match error {
                JsInvokeError::Aborted => CommandError::Aborted,
                JsInvokeError::Callback(error) => CommandError::Execution(error.to_string()),
            })?;
        match serde_json::from_value::<JsCommandOutcome>(result)
            .map_err(|error| CommandError::Execution(format!("invalid command result: {error}")))?
        {
            JsCommandOutcome::Handled => Ok(CommandOutcome::Handled),
            JsCommandOutcome::Transform { text } => Ok(CommandOutcome::TransformInput(text)),
        }
    }
}

struct JsProviderPlugin {
    id: PluginId,
    hooks: Vec<JsAgentHook>,
    dynamic_hooks: bool,
    lease: Arc<JsGenerationLease>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum JsUserBashOverride {
    Result {
        result: pi_plugin::UserBashResult,
    },
    Operations {
        #[serde(rename = "operationsCallbackId")]
        operations_callback_id: String,
    },
}

struct JsUserBashOperations {
    callback_id: String,
    lease: Arc<JsGenerationLease>,
    context: PluginContextHandle,
}

struct BashInvocationGuard {
    lease: Arc<JsGenerationLease>,
    invocation_id: String,
    finished: bool,
}

impl Drop for BashInvocationGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.lease.dispatcher.cancel(&self.invocation_id);
        }
    }
}

#[async_trait]
impl pi_plugin::UserBashOperations for JsUserBashOperations {
    async fn execute(
        &self,
        request: pi_plugin::UserBashRequest,
    ) -> Result<Option<i32>, PluginError> {
        let invocation_id = format!(
            "js-invocation-{}",
            NEXT_JS_INVOCATION_ID.fetch_add(1, Ordering::Relaxed)
        );
        let mut guard = BashInvocationGuard {
            lease: self.lease.clone(),
            invocation_id: invocation_id.clone(),
            finished: false,
        };
        let invocation = JsInvocation {
            invocation_id,
            generation_id: self.lease.generation_id.clone(),
            callback_id: self.callback_id.clone(),
            kind: JsInvocationKind::UserBash,
            payload: json!({"command":request.command, "cwd":request.cwd}),
        };
        let result = tokio::select! {
            result = self.lease.dispatcher.invoke_with_bash_output(invocation, self.context.clone(), request.on_data) => result,
            () = request.signal.wait() => return Err(PluginError::Failure("custom shell execution aborted".into())),
        };
        guard.finished = true;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Exit {
            exit_code: Option<i32>,
        }
        let result: Exit = serde_json::from_value(
            result.map_err(|error| PluginError::Failure(error.to_string()))?,
        )
        .map_err(invalid_session_result)?;
        Ok(result.exit_code)
    }
}

impl JsProviderPlugin {
    async fn hook_snapshot(&self, name: &'static str) -> Result<Vec<JsAgentHook>, PluginError> {
        if self.dynamic_hooks {
            match self.lease.snapshot_hooks(name).await {
                Ok(Some(snapshot)) => {
                    return Ok(snapshot
                        .into_iter()
                        .map(|hook| JsAgentHook {
                            source_path: hook.source_path,
                            plugin_id: PluginId::new(hook.plugin_id),
                            name: name.to_string(),
                            callback_id: hook.callback_id,
                        })
                        .collect());
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(PluginError::Failure(format!(
                        "cannot snapshot JavaScript {name} hooks: {error}"
                    )));
                }
            }
        }
        Ok(self
            .hooks
            .iter()
            .filter(|hook| hook.name == name)
            .cloned()
            .collect())
    }
}

#[pi_plugin::provider_plugin]
impl ProviderPlugin for JsProviderPlugin {
    fn id(&self) -> PluginId {
        self.id.clone()
    }

    async fn before_provider_request(
        &self,
        context: ProviderPluginContext,
        event: BeforeProviderRequestEvent,
    ) -> Result<Option<Arc<RawValue>>, PluginError> {
        let original = event.payload;
        let mut payload = original.clone();
        let hooks = self.hook_snapshot("before_provider_request").await?;
        for hook in &hooks {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let result = match self
                .lease
                .invoke(
                    &hook.callback_id,
                    JsInvocationKind::ProviderHook,
                    json!({
                        "hook": "before_provider_request",
                        "context": {
                            "pluginId": callback_context.plugin_id().as_str(),
                            "generation": callback_context.generation(),
                            "providerId": callback_context.provider_id().as_str(),
                            "modelId": callback_context.model_id().as_str(),
                            "cwd": callback_context.cwd().to_string_lossy(),
                            "workspace": callback_context.workspace().spec(),
                        },
                        "event": {
                            "type": "before_provider_request",
                            "payload": payload,
                        },
                    }),
                    callback_context.plugin_context_handle(),
                    Some(callback_context.signal()),
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    let message = match error {
                        JsInvokeError::Aborted => "JavaScript hook was aborted".to_string(),
                        JsInvokeError::Callback(error) => error.message,
                    };
                    callback_context.report_hook_error("before_provider_request", message);
                    continue;
                }
            };
            if !result.is_null() {
                payload = raw_from_value(&result).map_err(PluginError::Failure)?;
            }
        }
        Ok((payload.get() != original.get()).then_some(payload))
    }

    async fn before_provider_headers(
        &self,
        context: ProviderPluginContext,
        event: BeforeProviderHeadersEvent,
    ) -> Result<Option<std::collections::BTreeMap<String, Option<String>>>, PluginError> {
        let original = event.headers;
        let mut headers = original.clone();
        let hooks = self.hook_snapshot("before_provider_headers").await?;
        for hook in &hooks {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let result = match self
                .lease
                .invoke(
                    &hook.callback_id,
                    JsInvocationKind::ProviderHook,
                    json!({
                        "hook": "before_provider_headers",
                        "context": provider_hook_context(&callback_context),
                        "event": {
                            "type": "before_provider_headers",
                            "headers": headers,
                        },
                    }),
                    callback_context.plugin_context_handle(),
                    Some(callback_context.signal()),
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    report_provider_invoke_error(
                        &callback_context,
                        "before_provider_headers",
                        error,
                    );
                    continue;
                }
            };
            match serde_json::from_value(result) {
                Ok(replacement) => headers = replacement,
                Err(error) => callback_context.report_hook_error(
                    "before_provider_headers",
                    format!("invalid JavaScript header result: {error}"),
                ),
            }
        }
        Ok((headers != original).then_some(headers))
    }

    async fn after_provider_response(
        &self,
        context: ProviderPluginContext,
        event: AfterProviderResponseEvent,
    ) -> Result<(), PluginError> {
        let hooks = self.hook_snapshot("after_provider_response").await?;
        for hook in &hooks {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            if let Err(error) = self
                .lease
                .invoke(
                    &hook.callback_id,
                    JsInvocationKind::ProviderHook,
                    json!({
                        "hook": "after_provider_response",
                        "context": provider_hook_context(&callback_context),
                        "event": {
                            "type": "after_provider_response",
                            "status": event.status,
                            "headers": event.headers,
                        },
                    }),
                    callback_context.plugin_context_handle(),
                    Some(callback_context.signal()),
                )
                .await
            {
                report_provider_invoke_error(&callback_context, "after_provider_response", error);
            }
        }
        Ok(())
    }
}

fn provider_hook_context(context: &ProviderPluginContext) -> Value {
    json!({
        "pluginId": context.plugin_id().as_str(),
        "generation": context.generation(),
        "providerId": context.provider_id().as_str(),
        "modelId": context.model_id().as_str(),
        "cwd": context.cwd().to_string_lossy(),
        "workspace": context.workspace().spec(),
    })
}

fn report_provider_invoke_error(
    context: &ProviderPluginContext,
    hook: &'static str,
    error: JsInvokeError,
) {
    let message = match error {
        JsInvokeError::Aborted => "JavaScript hook was aborted".to_string(),
        JsInvokeError::Callback(error) => error.message,
    };
    context.report_hook_error(hook, message);
}

impl JsPlugin {
    async fn session_hook_snapshot(
        &self,
        name: &'static str,
    ) -> Result<Vec<JsAgentHook>, PluginError> {
        if self.dynamic_hooks {
            match self.lease.snapshot_hooks(name).await {
                Ok(Some(snapshot)) => {
                    return Ok(snapshot
                        .into_iter()
                        .map(|hook| JsAgentHook {
                            source_path: hook.source_path,
                            plugin_id: PluginId::new(hook.plugin_id),
                            name: name.to_string(),
                            callback_id: hook.callback_id,
                        })
                        .collect());
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(PluginError::Failure(format!(
                        "cannot snapshot JavaScript {name} hooks: {error}"
                    )));
                }
            }
        }
        Ok(self
            .session_hooks
            .iter()
            .filter(|hook| hook.name == name)
            .cloned()
            .collect())
    }

    async fn session_invoke(
        &self,
        name: &'static str,
        context: &SessionPluginContext,
        event: Value,
        signal: Option<&AbortSignal>,
        stop_on_cancel: bool,
    ) -> Result<Value, PluginError> {
        let mut last = Value::Null;
        let hooks = self.session_hook_snapshot(name).await?;
        let mut event = Some(event);
        for (index, hook) in hooks.iter().enumerate() {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let callback_event = if index + 1 == hooks.len() {
                event.take().expect("last JavaScript session hook event")
            } else {
                event
                    .as_ref()
                    .expect("JavaScript session hook event")
                    .clone()
            };
            let result = match self
                .lease
                .invoke(
                    &hook.callback_id,
                    JsInvocationKind::SessionHook,
                    hook_invocation_payload(
                        name,
                        session_context_value(&callback_context),
                        callback_event,
                    ),
                    callback_context.plugin_context_handle(),
                    signal,
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    callback_context.report_hook_error(
                        name,
                        match error {
                            JsInvokeError::Aborted => {
                                "JavaScript session hook was aborted".to_string()
                            }
                            JsInvokeError::Callback(error) => error.message,
                        },
                    );
                    continue;
                }
            };
            if !result.is_null() {
                let cancelled = result.get("cancel").and_then(Value::as_bool) == Some(true);
                last = result;
                if cancelled && stop_on_cancel {
                    break;
                }
            }
        }
        Ok(last)
    }

    async fn session_notify(
        &self,
        name: &'static str,
        context: &SessionPluginContext,
        event: Value,
    ) -> Result<(), PluginError> {
        self.session_invoke(name, context, event, None, false)
            .await
            .map(drop)
    }
}

fn session_context_value(context: &SessionPluginContext) -> Value {
    let identity = context.identity();
    json!({
        "pluginId": context.plugin_id().as_str(),
        "generation": context.generation(),
        "session": {
            "id": identity.id,
            "path": identity.path,
            "cwd": identity.cwd,
            "workspace": context.workspace().spec(),
            "parentSessionId": identity.parent_session_id,
        },
    })
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsSessionBeforeSwitchResult {
    #[serde(default)]
    cancel: bool,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsSessionBeforeForkResult {
    #[serde(default)]
    cancel: bool,
    #[serde(default)]
    skip_conversation_restore: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsCompactionResult {
    #[serde(default)]
    first_kept_entry_id: Option<String>,
    summary: String,
    tokens_before: u64,
    #[serde(default)]
    details: Option<Value>,
    #[serde(default)]
    usage: Option<Usage>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsSessionBeforeCompactResult {
    #[serde(default)]
    cancel: bool,
    #[serde(default)]
    compaction: Option<JsCompactionResult>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsSessionBeforeTreeResult {
    #[serde(default)]
    cancel: bool,
    #[serde(default)]
    summary: Option<JsSessionTreeSummary>,
    #[serde(default)]
    custom_instructions: Option<String>,
    #[serde(default)]
    replace_instructions: Option<bool>,
    #[serde(default)]
    label: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsSessionTreeSummary {
    summary: String,
    #[serde(default)]
    details: Option<Value>,
    #[serde(default)]
    usage: Option<Usage>,
}

fn invalid_session_result(error: serde_json::Error) -> PluginError {
    PluginError::Failure(format!("invalid JavaScript session hook result: {error}"))
}

fn sorted_strings(values: &HashSet<String>) -> Vec<&str> {
    let mut values = values.iter().map(String::as_str).collect::<Vec<_>>();
    values.sort_unstable();
    values
}

fn session_start_reason(reason: SessionStartReason) -> &'static str {
    match reason {
        SessionStartReason::Startup => "startup",
        SessionStartReason::Reload => "reload",
        SessionStartReason::New => "new",
        SessionStartReason::Resume => "resume",
        SessionStartReason::Fork => "fork",
    }
}

fn session_shutdown_reason(reason: SessionShutdownReason) -> &'static str {
    match reason {
        SessionShutdownReason::Quit => "quit",
        SessionShutdownReason::Reload => "reload",
        SessionShutdownReason::New => "new",
        SessionShutdownReason::Resume => "resume",
        SessionShutdownReason::Fork => "fork",
    }
}

fn session_switch_reason(reason: SessionSwitchReason) -> &'static str {
    match reason {
        SessionSwitchReason::New => "new",
        SessionSwitchReason::Resume => "resume",
    }
}

fn session_fork_position(position: SessionForkPosition) -> &'static str {
    match position {
        SessionForkPosition::Before => "before",
        SessionForkPosition::At => "at",
    }
}

struct JsTool {
    namespace: Option<pi_plugin::ToolNamespace>,
    callback_id: String,
    prepare_callback_id: Option<String>,
    spec: ToolSpec,
    lease: Arc<JsGenerationLease>,
}

impl JsTool {
    fn new(manifest: JsToolManifest, lease: Arc<JsGenerationLease>) -> Self {
        Self {
            namespace: manifest.namespace,
            callback_id: manifest.callback_id,
            prepare_callback_id: manifest.prepare_callback_id,
            spec: ToolSpec {
                output_schema: None,
                constrained_sampling: None,
                name: manifest.name,
                label: manifest.label,
                description: manifest.description,
                parameters: raw_from_value(&manifest.parameters)
                    .expect("JavaScript tool parameters are valid JSON"),
                execution_mode: manifest.execution_mode,
                prompt_snippet: manifest.prompt_snippet,
                prompt_guidelines: manifest.prompt_guidelines,
            },
            lease,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsToolResult {
    content: Vec<ContentBlock>,
    #[serde(default, deserialize_with = "present_structured_content")]
    structured_content: Option<Value>,
    #[serde(default)]
    details: Option<Value>,
    #[serde(default)]
    usage: Option<Usage>,
    #[serde(default)]
    added_tool_names: Option<Vec<String>>,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    terminate: bool,
}

#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsToolResultPatch {
    #[serde(default)]
    content: Option<Vec<ContentBlock>>,
    #[serde(default, deserialize_with = "present_structured_content")]
    structured_content: Option<Value>,
    #[serde(default)]
    details: Option<Value>,
    #[serde(default)]
    usage: Option<Usage>,
    #[serde(default)]
    added_tool_names: Option<Vec<String>>,
    #[serde(default)]
    is_error: Option<bool>,
    #[serde(default)]
    terminate: Option<bool>,
}

fn present_structured_content<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

impl JsToolResultPatch {
    fn into_core(self) -> ToolResultPatch {
        ToolResultPatch {
            content: self.content,
            structured_content: self
                .structured_content
                .as_ref()
                .map(raw_from_value)
                .transpose()
                .expect("JavaScript tool-result patches contain valid JSON"),
            details: self
                .details
                .as_ref()
                .map(raw_from_value)
                .transpose()
                .expect("JavaScript tool-result patches contain valid JSON"),
            usage: self.usage,
            added_tool_names: self.added_tool_names,
            is_error: self.is_error,
            terminate: self.terminate,
        }
    }

    fn merge(&mut self, next: &Self) {
        if next.content.is_some() {
            self.content.clone_from(&next.content);
            self.structured_content.clone_from(&next.structured_content);
        } else if next.structured_content.is_some() {
            self.structured_content.clone_from(&next.structured_content);
        }
        if next.details.is_some() {
            self.details.clone_from(&next.details);
        }
        if next.usage.is_some() {
            self.usage.clone_from(&next.usage);
        }
        if next.added_tool_names.is_some() {
            self.added_tool_names.clone_from(&next.added_tool_names);
        }
        if next.is_error.is_some() {
            self.is_error = next.is_error;
        }
        if next.terminate.is_some() {
            self.terminate = next.terminate;
        }
    }
}

impl TryFrom<JsToolResult> for ToolResult {
    type Error = String;

    fn try_from(result: JsToolResult) -> Result<Self, Self::Error> {
        Ok(Self {
            content: result.content,
            structured_content: result
                .structured_content
                .as_ref()
                .map(raw_from_value)
                .transpose()?,
            details: result.details.as_ref().map(raw_from_value).transpose()?,
            usage: result.usage,
            added_tool_names: result.added_tool_names,
            is_error: result.is_error,
            terminate: result.terminate,
        })
    }
}

#[async_trait]
impl Tool for JsTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn prepare_arguments(
        &self,
        context: &ToolContext,
        input: Arc<RawValue>,
    ) -> Result<Arc<RawValue>, ToolError> {
        let Some(callback_id) = &self.prepare_callback_id else {
            return Ok(input);
        };
        let result = self
            .lease
            .invoke(
                callback_id,
                JsInvocationKind::ToolPrepareArguments,
                json!({ "input": input, "context": { "cwd": context.cwd(), "workspace": context.workspace().spec() } }),
                context.plugin_context_handle(),
                None,
            )
            .await
            .map_err(|error| match error {
                JsInvokeError::Aborted => ToolError::Aborted,
                JsInvokeError::Callback(error) => ToolError::InvalidArguments(error.to_string()),
            })?;
        raw_from_value(&result).map_err(ToolError::InvalidArguments)
    }

    async fn execute(
        &self,
        context: ToolContext,
        tool_call_id: ToolCallId,
        input: Arc<RawValue>,
        updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        let response = self
            .lease
            .invoke_tool(
                &self.callback_id,
                json!({
                "context": {
                    "cwd": context.cwd().to_string_lossy(),
                    "workspace": context.workspace().spec(),
                    "toolCallId": tool_call_id.as_str(),
                },
                "input": input,
                }),
                context.plugin_context_handle(),
                context.signal(),
                updates,
            )
            .await
            .map_err(|error| match error {
                JsInvokeError::Aborted => ToolError::Aborted,
                JsInvokeError::Callback(error) => ToolError::Execution(error.to_string()),
            })?;

        let result = serde_json::from_value::<JsToolResult>(response).map_err(|error| {
            ToolError::Execution(format!("invalid JavaScript tool result: {error}"))
        })?;
        ToolResult::try_from(result).map_err(|error| {
            ToolError::Execution(format!("invalid JavaScript tool result: {error}"))
        })
    }
}
