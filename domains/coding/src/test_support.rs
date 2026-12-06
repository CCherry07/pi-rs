//! Deterministic SDK configuration shared by composition and generation tests.

use std::sync::Arc;

use serde::Serialize;
use serde_json::{Value, value::RawValue};

use crate::Config;

pub(crate) fn raw_json(value: &impl Serialize) -> Arc<RawValue> {
    pi_test_support::raw_json_value(value)
}

pub(crate) fn json_value(raw: &RawValue) -> Value {
    serde_json::from_str(raw.get()).expect("test raw JSON must decode")
}

pub(crate) fn app_config(agent_dir: &std::path::Path, model: Option<&str>) -> Config {
    Config {
        workspace: None,
        features: crate::Features::default(),
        cwd: agent_dir.to_path_buf(),
        agent_dir: agent_dir.to_path_buf(),
        session_path: agent_dir.join("session.jsonl"),
        model: model.map(str::to_string),
        thinking: None,
        fallback_model: "gpt-4o-mini".to_string(),
        base_url: "https://fallback.example/v1".to_string(),
        api_key: None,
        provider: "openai-compatible".to_string(),
        requested_provider: None,
        trust_override: None,
        native_plugins: Vec::new(),
        extensions: Vec::new(),
        discover_extensions: true,
        disable_tools: false,
        selected_tools: None,
        offline: false,
        explicit_skill_paths: Vec::new(),
        discover_skills: true,
        explicit_prompt_paths: Vec::new(),
        discover_prompt_templates: true,
        workspace_preset: None,
        additional_dirs: Vec::new(),
        load_workspace_config: true,
        load_mcp_config: true,
        extension_flag_values: std::collections::BTreeMap::new(),
    }
}
