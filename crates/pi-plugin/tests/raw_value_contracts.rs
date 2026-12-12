use std::collections::BTreeMap;
use std::sync::Arc;

use pi_core::json::parse_raw_value;
use pi_plugin::{
    CustomEntryInput, ProviderRequest, RenderedSystemPrompt, SessionBoundaryDraft,
    SessionBoundaryDraftView, SessionTreeSummary, ToolCallPatch, ToolExecutionStartEvent,
    ToolResultPatch,
};
use serde_json::value::RawValue;

fn assert_raw(_: &Arc<RawValue>) {}
fn assert_optional_raw(_: &Option<Arc<RawValue>>) {}

#[test]
fn public_plugin_open_json_contracts_are_raw_values() {
    let raw = parse_raw_value(br#"{ "n": 1e+02, "n": 2 }"#).unwrap();

    let execution = ToolExecutionStartEvent {
        tool_call_id: "call-1".into(),
        tool_name: "fixture".into(),
        args: Arc::clone(&raw),
    };
    assert_raw(&execution.args);

    let call_patch = ToolCallPatch {
        arguments: Some(Arc::clone(&raw)),
        ..Default::default()
    };
    assert_optional_raw(&call_patch.arguments);

    let result_patch = ToolResultPatch {
        structured_content: Some(Arc::clone(&raw)),
        details: Some(Arc::clone(&raw)),
        ..Default::default()
    };
    assert_optional_raw(&result_patch.structured_content);
    assert_optional_raw(&result_patch.details);

    let prompt = RenderedSystemPrompt {
        text: "fixture".into(),
        options: Arc::clone(&raw),
        sections: None,
        transcript_sections: None,
        forced: false,
        active_tools: Vec::new(),
        hidden_tools: Vec::new(),
        contributions: Vec::new(),
    };
    assert_raw(&prompt.options);

    let custom = CustomEntryInput {
        custom_type: "fixture".into(),
        data: Some(Arc::clone(&raw)),
    };
    assert_optional_raw(&custom.data);

    let summary = SessionTreeSummary {
        summary: "fixture".into(),
        details: Some(Arc::clone(&raw)),
        usage: None,
    };
    assert_optional_raw(&summary.details);

    let boundary = SessionBoundaryDraft::invalid(Arc::clone(&raw));
    let SessionBoundaryDraftView::Invalid(boundary_raw) = boundary.view() else {
        panic!("invalid boundary must retain its raw value");
    };
    assert_raw(boundary_raw);

    let sampling_params = BTreeMap::from([("fixture".into(), Arc::clone(&raw))]);
    let request = ProviderRequest {
        model: "fixture/model".into(),
        model_spec: None,
        system_prompt: String::new(),
        messages: Vec::new(),
        tools: Vec::new(),
        thinking_level: Default::default(),
        thinking_budgets: None,
        max_output_tokens: None,
        cache_retention: None,
        headers: BTreeMap::new(),
        sampling_params,
        session_id: None,
        service_tier: None,
        thinking_display: None,
        metadata_user_id: None,
    };
    assert_raw(&request.sampling_params["fixture"]);
}
