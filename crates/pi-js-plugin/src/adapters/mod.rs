//! Rust-to-JS trait adapters for unified plugins, commands, providers, and tools.

mod command;
mod plugin;
mod provider;
mod tool;

pub(crate) use command::JsCommand;
#[cfg(test)]
pub(crate) use plugin::tool_result_value;
pub(crate) use plugin::{JsAgentHook, JsContextHooks, JsPlugin};
pub(crate) use provider::JsProviderPlugin;
pub(crate) use tool::JsTool;
#[cfg(test)]
pub(crate) use tool::{JsToolResult, JsToolResultPatch};

use std::sync::Arc;

use pi_core::AssistantMessage;
use pi_core::session::{AgentMessage, CompactionSettings, SharedSessionRecord};
use serde::Serialize;
use serde_json::Value;

#[derive(Serialize)]
pub(super) struct BoundaryBeforeSettleEventRef<'a> {
    #[serde(flatten)]
    pub(super) state: &'a pi_plugin::BoundaryState,
    #[serde(rename = "type")]
    pub(super) event_type: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct BoundaryTurnEventRef<'a> {
    #[serde(flatten)]
    pub(super) state: &'a pi_plugin::BoundaryState,
    #[serde(rename = "type")]
    pub(super) event_type: &'static str,
    pub(super) turn_index: u64,
    pub(super) message: &'a Arc<AssistantMessage>,
    pub(super) tool_results: &'a [pi_core::ToolResultMessage],
    pub(super) message_entry_id: &'a Option<String>,
    pub(super) tool_result_entry_ids: &'a [String],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct JsFileOperationsRef<'a> {
    pub(super) read: Vec<&'a str>,
    pub(super) written: Vec<&'a str>,
    pub(super) edited: Vec<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct JsCompactionPreparationRef<'a> {
    pub(super) first_kept_entry_id: Option<&'a str>,
    pub(super) messages_to_summarize: &'a [AgentMessage],
    pub(super) turn_prefix_messages: &'a [AgentMessage],
    pub(super) retained_tail: &'a [AgentMessage],
    pub(super) is_split_turn: bool,
    pub(super) tokens_before: u64,
    pub(super) previous_summary: Option<&'a str>,
    #[serde(rename = "fileOps")]
    pub(super) file_operations: JsFileOperationsRef<'a>,
    pub(super) settings: &'a CompactionSettings,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct JsSessionBeforeCompactEventRef<'a> {
    #[serde(rename = "type")]
    pub(super) event_type: &'static str,
    pub(super) preparation: JsCompactionPreparationRef<'a>,
    pub(super) branch_entries: &'a [SharedSessionRecord],
    pub(super) custom_instructions: Option<&'a str>,
    pub(super) reason: pi_core::session::CompactionReason,
    pub(super) will_retry: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct JsTreePreparationRef<'a> {
    pub(super) target_id: Option<&'a str>,
    pub(super) old_leaf_id: Option<&'a str>,
    pub(super) common_ancestor_id: Option<&'a str>,
    pub(super) entries_to_summarize: &'a [SharedSessionRecord],
    pub(super) user_wants_summary: bool,
    pub(super) custom_instructions: Option<&'a str>,
    pub(super) replace_instructions: bool,
    pub(super) label: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct JsSessionBeforeTreeEventRef<'a> {
    #[serde(rename = "type")]
    pub(super) event_type: &'static str,
    pub(super) preparation: JsTreePreparationRef<'a>,
}

pub(super) fn hook_invocation_payload(name: &str, context: Value, event: Value) -> Value {
    let mut payload = serde_json::Map::new();
    payload.insert("hook".to_string(), Value::String(name.to_string()));
    payload.insert("context".to_string(), context);
    payload.insert("event".to_string(), event);
    Value::Object(payload)
}
