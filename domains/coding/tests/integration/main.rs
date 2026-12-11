// Keep the product integration suites in one binary so they share linking and
// process initialization, and libtest can schedule their isolated fixtures together.
use serde::Serialize;
use serde_json::{Value, value::RawValue};
use std::sync::Arc;

fn raw_json(value: &impl Serialize) -> Arc<RawValue> {
    pi_test_support::raw_json_value(value)
}

fn json_value(raw: &RawValue) -> Value {
    serde_json::from_str(raw.get()).expect("test raw JSON must decode")
}

fn optional_json_value(raw: Option<&Arc<RawValue>>) -> Option<Value> {
    raw.map(|value| json_value(value))
}

mod budget_gate;
mod codemode;
mod codemode_models;
mod daemon_sessions;
mod features;
mod mcp_auth;
mod mcp_configuration;
mod mcp_deferred;
mod mcp_lifecycle;
mod mcp_notifications;
mod mcp_recovery;
mod mcp_reload;
mod mcp_resources;
mod mcp_test_support;
mod plugin_history_reload;
mod reload_state;
mod responses_history;
mod tool_result_images;
mod workspace_switching;
