use std::collections::{BTreeMap, HashMap};

use pi_core::{
    ModelId, ModelSpec, ResponseMetadataPatch, StopReason, StreamEvent, ToolCallId, Usage,
};
use pi_plugin::ProviderError;
use pi_provider::{
    apply_openrouter_reported_cost, combine_openrouter_raw_stop_reason,
    openrouter_empty_stop_error, read_openrouter_native_finish_reason,
};
use serde_json::Value;

use crate::completions_reasoning::{
    CompletionsThinkingSignature, OPENAI_COMPLETIONS_REASONING_FIELDS,
    append_openai_reasoning_detail, encode_thinking_signature, parse_openai_reasoning_detail,
};

struct TrackedToolCall {
    content_index: usize,
    name: String,
    grammar: Option<(String, pi_provider::GrammarInputBuffer)>,
}

pub(crate) struct ChunkState {
    text_index: Option<usize>,
    thinking_index: Option<usize>,
    has_visible_output: bool,
    tools: Vec<TrackedToolCall>,
    tools_by_index: HashMap<usize, usize>,
    tools_by_id: HashMap<String, usize>,
    grammar_properties: BTreeMap<String, String>,
    next_index: usize,
    reason: Option<StopReason>,
    finish_error: Option<String>,
    native_finish_reason: Option<String>,
    streamed_reasoning_field: Option<String>,
    streamed_reasoning_opaque: Option<String>,
    streamed_reasoning_details: Option<Vec<Value>>,
    usage: Usage,
    closed: bool,
    supports_finish_reason: bool,
    saw_finish_reason: bool,
    provider_id: Option<String>,
    is_openrouter: bool,
    model_spec: Option<ModelSpec>,
    requested_model: Option<String>,
    response_id: Option<String>,
    response_model: Option<String>,
}

impl Default for ChunkState {
    fn default() -> Self {
        Self::new(true)
    }
}

impl ChunkState {
    pub(crate) fn new(supports_finish_reason: bool) -> Self {
        Self {
            text_index: None,
            thinking_index: None,
            has_visible_output: false,
            tools: Vec::new(),
            tools_by_index: HashMap::new(),
            tools_by_id: HashMap::new(),
            grammar_properties: BTreeMap::new(),
            next_index: 0,
            reason: None,
            finish_error: None,
            native_finish_reason: None,
            streamed_reasoning_field: None,
            streamed_reasoning_opaque: None,
            streamed_reasoning_details: None,
            usage: Usage::default(),
            closed: false,
            supports_finish_reason,
            saw_finish_reason: false,
            provider_id: None,
            is_openrouter: false,
            model_spec: None,
            requested_model: None,
            response_id: None,
            response_model: None,
        }
    }

    pub(crate) fn with_grammar(mut self, properties: BTreeMap<String, String>) -> Self {
        self.grammar_properties = properties;
        self
    }

    pub(crate) fn with_provider_context(
        mut self,
        provider_id: &str,
        is_openrouter: bool,
        model_spec: Option<ModelSpec>,
    ) -> Self {
        self.provider_id = Some(provider_id.to_string());
        self.is_openrouter = is_openrouter;
        self.model_spec = model_spec;
        self
    }

    pub(crate) fn for_model(supports_finish_reason: bool, model: &ModelId) -> Self {
        Self {
            requested_model: Some(model.as_str().to_string()),
            ..Self::new(supports_finish_reason)
        }
    }
}

pub(crate) fn consume_json(
    state: &mut ChunkState,
    data: &str,
) -> Result<Vec<StreamEvent>, ProviderError> {
    let value = serde_json::from_str(data).map_err(|error| {
        ProviderError::Protocol(format!(
            "invalid SSE JSON: {error}; data={}",
            truncate(data, 500)
        ))
    })?;
    state.consume(&value)
}

impl ChunkState {
    fn consume(&mut self, chunk: &Value) -> Result<Vec<StreamEvent>, ProviderError> {
        let mut events = Vec::new();
        let response_id = chunk
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| self.response_id.as_deref() != Some(*value));
        let response_model = chunk
            .get("model")
            .and_then(Value::as_str)
            .filter(|value| self.response_model.as_deref() != Some(*value));
        if response_id.is_some() || response_model.is_some() {
            let response_id = response_id.map(str::to_string);
            let concrete_model = response_model.map(str::to_string);
            if let Some(value) = &response_id {
                self.response_id = Some(value.clone());
            }
            if let Some(value) = &concrete_model {
                self.response_model = Some(value.clone());
            }
            events.push(StreamEvent::Metadata {
                patch: ResponseMetadataPatch {
                    response_id,
                    response_model: concrete_model
                        .filter(|value| self.requested_model.as_deref() != Some(value.as_str())),
                    ..ResponseMetadataPatch::default()
                },
            });
        }
        let mut saw_chunk_usage = false;
        if let Some(usage) = chunk.get("usage").filter(|value| !value.is_null()) {
            saw_chunk_usage = true;
            self.apply_usage(usage, &mut events);
        }
        if let Some(message) = chunk.pointer("/error/message").and_then(Value::as_str) {
            return Err(ProviderError::Failure(message.to_string()));
        }
        let Some(choice) = chunk.pointer("/choices/0") else {
            return Ok(events);
        };
        // Fallback: some providers (e.g., Moonshot/Kimi) emit usage inside choice.usage.
        if !saw_chunk_usage
            && let Some(usage) = choice.get("usage").filter(|value| !value.is_null())
        {
            self.apply_usage(usage, &mut events);
        }
        if self.is_openrouter
            && let Some(native) = read_openrouter_native_finish_reason(choice)
        {
            self.native_finish_reason = Some(native.to_string());
        }
        let delta = choice.get("delta").unwrap_or(&Value::Null);
        let reasoning = OPENAI_COMPLETIONS_REASONING_FIELDS
            .into_iter()
            .find_map(|field| {
                delta
                    .get(field)
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(|value| (field, value))
            });
        if let Some((field, value)) = reasoning {
            let wire_field =
                if self.provider_id.as_deref() == Some("opencode-go") && field == "reasoning" {
                    "reasoning_content"
                } else {
                    field
                };
            self.streamed_reasoning_field = Some(wire_field.to_string());
            let index = self.ensure_thinking_index(&mut events);
            events.push(StreamEvent::ThinkingDelta {
                content_index: index,
                delta: value.to_string(),
            });
        }
        if let Some(opaque) = delta
            .get("reasoning_opaque")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            self.ensure_thinking_index(&mut events);
            self.streamed_reasoning_opaque = Some(opaque.to_string());
        }
        if let Some(details) = delta.get("reasoning_details").and_then(Value::as_array) {
            for raw_detail in details {
                if let Some(detail) = parse_openai_reasoning_detail(raw_detail) {
                    self.ensure_thinking_index(&mut events);
                    let list = self.streamed_reasoning_details.get_or_insert_with(Vec::new);
                    append_openai_reasoning_detail(list, detail);
                }
            }
        }
        if let Some(value) = delta
            .get("content")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        {
            self.has_visible_output = true;
            let index = *self.text_index.get_or_insert_with(|| {
                let index = self.next_index;
                self.next_index += 1;
                events.push(StreamEvent::TextStart {
                    content_index: index,
                });
                index
            });
            events.push(StreamEvent::TextDelta {
                content_index: index,
                delta: value.to_string(),
            });
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                self.has_visible_output = true;
                let stream_index = call
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|i| i as usize);
                let call_id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let custom = call.get("custom");
                let function = call.get("function");
                let name = custom
                    .and_then(|c| c["name"].as_str())
                    .or_else(|| function.and_then(|f| f["name"].as_str()))
                    .unwrap_or_default();

                let existing_slot = stream_index
                    .and_then(|idx| self.tools_by_index.get(&idx).copied())
                    .or_else(|| call_id.and_then(|id| self.tools_by_id.get(id).copied()));

                let slot_idx = if let Some(slot_idx) = existing_slot {
                    if let Some(idx) = stream_index {
                        self.tools_by_index.insert(idx, slot_idx);
                    }
                    if let Some(id) = call_id {
                        self.tools_by_id.insert(id.to_string(), slot_idx);
                    }
                    let tracked = &mut self.tools[slot_idx];
                    if tracked.name.is_empty() && !name.is_empty() {
                        tracked.name = name.to_string();
                    }
                    if (custom.is_some() || call["type"] == "custom")
                        && function.is_none()
                        && tracked.grammar.is_none()
                    {
                        let effective_name = tracked.name.as_str();
                        let property =
                            self.grammar_properties.get(effective_name).ok_or_else(|| {
                                ProviderError::Protocol(format!(
                                    "Received custom tool call for unconfigured grammar tool {effective_name}"
                                ))
                            })?;
                        tracked.grammar =
                            Some((property.clone(), pi_provider::GrammarInputBuffer::default()));
                    }
                    slot_idx
                } else {
                    let grammar =
                        if (custom.is_some() || call["type"] == "custom") && function.is_none() {
                            let property = self.grammar_properties.get(name).ok_or_else(|| {
                                ProviderError::Protocol(format!(
                                    "Received custom tool call for unconfigured grammar tool {name}"
                                ))
                            })?;
                            Some((property.clone(), pi_provider::GrammarInputBuffer::default()))
                        } else {
                            None
                        };
                    let content_index = self.next_index;
                    self.next_index += 1;
                    events.push(StreamEvent::ToolCallStart {
                        content_index,
                        id: ToolCallId::new(call_id.unwrap_or_default()),
                        name: name.to_string(),
                    });
                    let slot_idx = self.tools.len();
                    self.tools.push(TrackedToolCall {
                        content_index,
                        name: name.to_string(),
                        grammar,
                    });
                    if let Some(idx) = stream_index {
                        self.tools_by_index.insert(idx, slot_idx);
                    }
                    if let Some(id) = call_id {
                        self.tools_by_id.insert(id.to_string(), slot_idx);
                    }
                    slot_idx
                };

                let tracked = &mut self.tools[slot_idx];
                if let Some((property, buffer)) = tracked.grammar.as_mut() {
                    if let Some(input) = custom.and_then(|c| c["input"].as_str())
                        && let Some(delta) = buffer
                            .append(property, input)
                            .map_err(ProviderError::Protocol)?
                    {
                        events.push(StreamEvent::ToolCallDelta {
                            content_index: tracked.content_index,
                            arguments_delta: delta,
                        });
                    }
                    continue;
                }
                if let Some(value) = function
                    .and_then(|f| f["arguments"].as_str())
                    .filter(|v| !v.is_empty())
                {
                    events.push(StreamEvent::ToolCallDelta {
                        content_index: tracked.content_index,
                        arguments_delta: value.to_string(),
                    });
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.saw_finish_reason = true;
            let (mapped, error_msg) = match reason {
                "stop" | "end" => (StopReason::Stop, None),
                "length" => (StopReason::Length, None),
                "tool_calls" | "function_call" => (StopReason::ToolUse, None),
                other => (
                    StopReason::Error,
                    Some(format!("Provider finish_reason: {other}")),
                ),
            };
            self.reason = Some(mapped);
            self.finish_error = error_msg;
            let raw_stop = if let Some(native) = self.native_finish_reason.as_deref() {
                combine_openrouter_raw_stop_reason(reason, native)
            } else {
                reason.to_string()
            };
            events.push(StreamEvent::Metadata {
                patch: ResponseMetadataPatch {
                    raw_stop_reason: Some(raw_stop),
                    ..ResponseMetadataPatch::default()
                },
            });
            events.extend(self.close()?);
        }
        Ok(events)
    }

    fn apply_usage(&mut self, raw_usage: &Value, events: &mut Vec<StreamEvent>) {
        let mut usage = parse_usage(raw_usage);
        if let Some(model_spec) = &self.model_spec {
            usage.cost = model_spec.cost.calculate(&usage);
        }
        if self.is_openrouter {
            apply_openrouter_reported_cost(&mut usage, raw_usage);
        }
        self.usage = usage.clone();
        events.push(StreamEvent::Metadata {
            patch: ResponseMetadataPatch {
                usage: Some(usage),
                ..Default::default()
            },
        });
    }

    fn ensure_thinking_index(&mut self, events: &mut Vec<StreamEvent>) -> usize {
        *self.thinking_index.get_or_insert_with(|| {
            let index = self.next_index;
            self.next_index += 1;
            events.push(StreamEvent::ThinkingStart {
                content_index: index,
            });
            index
        })
    }

    fn build_thinking_signature(&mut self) -> Option<String> {
        if let Some(details) = self.streamed_reasoning_details.take() {
            return Some(encode_thinking_signature(
                &CompletionsThinkingSignature::Details(details),
            ));
        }
        if let Some(opaque) = self.streamed_reasoning_opaque.take() {
            return Some(encode_thinking_signature(
                &CompletionsThinkingSignature::Opaque {
                    field: self.streamed_reasoning_field.take(),
                    opaque,
                },
            ));
        }
        self.streamed_reasoning_field
            .take()
            .map(|field| encode_thinking_signature(&CompletionsThinkingSignature::Field(field)))
    }

    fn close(&mut self) -> Result<Vec<StreamEvent>, ProviderError> {
        if self.closed {
            return Ok(Vec::new());
        }
        self.closed = true;
        let mut events = Vec::new();
        if let Some(index) = self.thinking_index {
            events.push(StreamEvent::ThinkingEnd {
                content_index: index,
                thinking_signature: self.build_thinking_signature(),
            });
        }
        if let Some(index) = self.text_index {
            events.push(StreamEvent::TextEnd {
                content_index: index,
                text_signature: None,
            });
        }
        for tracked in &mut self.tools {
            if let Some((property, buffer)) = tracked.grammar.as_mut()
                && let Some(delta) = buffer
                    .close(property, None)
                    .map_err(ProviderError::Protocol)?
            {
                events.push(StreamEvent::ToolCallDelta {
                    content_index: tracked.content_index,
                    arguments_delta: delta,
                });
            }
            events.push(StreamEvent::ToolCallEnd {
                content_index: tracked.content_index,
                thought_signature: None,
            });
        }
        Ok(events)
    }

    pub(crate) fn finish(&mut self) -> Result<Vec<StreamEvent>, ProviderError> {
        if self.supports_finish_reason && !self.saw_finish_reason {
            return Err(ProviderError::Protocol(
                "stream ended without finish_reason".to_string(),
            ));
        }
        if self.reason.is_none() {
            self.reason = Some(if self.tools.is_empty() {
                StopReason::Stop
            } else {
                StopReason::ToolUse
            });
        }
        let events = self.close()?;
        if let Some(native) = self.native_finish_reason.as_deref()
            && self.reason == Some(StopReason::Stop)
            && let Some(msg) = openrouter_empty_stop_error("stop", native, self.has_visible_output)
        {
            return Err(ProviderError::Failure(msg));
        }
        if self.reason == Some(StopReason::Error) {
            return Err(ProviderError::Failure(
                self.finish_error
                    .take()
                    .unwrap_or_else(|| "Provider returned an error stop reason".to_string()),
            ));
        }
        let mut out = events;
        out.push(StreamEvent::Done {
            reason: self.reason.unwrap_or(StopReason::Stop),
            usage: self.usage.clone(),
        });
        Ok(out)
    }
}

fn parse_usage(value: &Value) -> Usage {
    let prompt = value
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = value
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = value
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .or_else(|| value.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
        .or_else(|| value.get("cached_tokens").and_then(Value::as_u64))
        .unwrap_or(0);
    let cache_write = value
        .pointer("/prompt_tokens_details/cache_write_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let input = value
        .get("prompt_cache_miss_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            prompt
                .saturating_sub(cache_read)
                .saturating_sub(cache_write)
        });
    Usage {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h: None,
        reasoning: Some(
            value
                .pointer("/completion_tokens_details/reasoning_tokens")
                .and_then(Value::as_u64)
                .or_else(|| value.get("reasoning_tokens").and_then(Value::as_u64))
                .unwrap_or(0),
        ),
        image_output: None,
        total_tokens: input + output + cache_read + cache_write,
        cost: pi_core::UsageCost::default(),
    }
}

fn truncate(value: &str, max: usize) -> &str {
    value.get(..max).unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn custom_tool_chunks_escape_input_and_close_empty_input() {
        for source in ["", "text(\"你好\");\n"] {
            let mut state = ChunkState::default()
                .with_grammar(BTreeMap::from([("execute".into(), "source".into())]));
            let mut events = state.consume(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call","type":"custom","custom":{"name":"execute","input":""}}]}}]})).unwrap();
            events.extend(state.consume(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"custom":{"input":source}}]},"finish_reason":"tool_calls"}]})).unwrap());
            let arguments = events
                .iter()
                .filter_map(|event| match event {
                    StreamEvent::ToolCallDelta {
                        arguments_delta, ..
                    } => Some(arguments_delta.as_str()),
                    _ => None,
                })
                .collect::<String>();
            assert_eq!(
                serde_json::from_str::<Value>(&arguments).unwrap(),
                json!({"source":source})
            );
            assert!(matches!(
                events.last(),
                Some(StreamEvent::ToolCallEnd { .. })
            ));
        }
    }

    #[test]
    fn observed_usage_precedes_closing_content_and_defaults_reasoning_to_zero() {
        let mut state = ChunkState::default();
        state
            .consume(&json!({"choices":[{"delta":{"content":"ok"}}]}))
            .unwrap();
        let events = state.consume(&json!({"choices":[{"delta":{},"finish_reason":"stop"}], "usage":{"prompt_tokens":10,"completion_tokens":4}})).unwrap();
        let usage = events
            .iter()
            .position(
                |event| matches!(event, StreamEvent::Metadata { patch } if patch.usage.is_some()),
            )
            .unwrap();
        let end = events
            .iter()
            .position(|event| matches!(event, StreamEvent::TextEnd { .. }))
            .unwrap();
        assert!(usage < end);
        assert_eq!(state.usage.reasoning, Some(0));
        assert_eq!(
            parse_usage(&json!({"reasoning_tokens":3})).reasoning,
            Some(3)
        );
    }

    #[test]
    fn parses_text_tools_and_cached_usage() {
        let mut state = ChunkState::default();
        let text = state
            .consume(&json!({"choices":[{"delta":{"content":"hi"}}]}))
            .unwrap();
        assert!(matches!(
            text[0],
            StreamEvent::TextStart { content_index: 0 }
        ));
        state.consume(&json!({"choices":[{"delta":{"tool_calls":[{"index":4,"id":"c1","function":{"name":"echo","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12,"prompt_tokens_details":{"cached_tokens":3}}})).unwrap();
        let done = state.finish().unwrap();
        assert!(
            matches!(&done[0], StreamEvent::Done { reason:StopReason::ToolUse, usage } if usage.input == 7)
        );
    }

    #[test]
    fn missing_finish_reason_is_configurable_for_compatible_servers() {
        let mut strict = ChunkState::new(true);
        strict
            .consume(&json!({"choices":[{"delta":{"content":"hi"}}]}))
            .unwrap();
        assert!(strict.finish().is_err());

        let mut inferred = ChunkState::new(false);
        inferred
            .consume(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"echo","arguments":"{}"}}]}}]}))
            .unwrap();
        assert!(matches!(
            inferred.finish().unwrap().last(),
            Some(StreamEvent::Done {
                reason: StopReason::ToolUse,
                ..
            })
        ));
    }

    #[test]
    fn preserves_completion_identity_concrete_model_and_raw_finish_reason() {
        let mut state = ChunkState::for_model(true, &ModelId::new("requested-model"));
        let events = state
            .consume(&json!({
                "id": "chatcmpl-1",
                "model": "resolved-model",
                "choices": [{"delta": {}, "finish_reason": "length"}]
            }))
            .unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Metadata { patch }
                if patch.response_id.as_deref() == Some("chatcmpl-1")
                    && patch.response_model.as_deref() == Some("resolved-model")
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Metadata { patch }
                if patch.raw_stop_reason.as_deref() == Some("length")
        )));
    }

    #[test]
    fn parses_choice_usage_openrouter_cost_native_finish_reason_and_reasoning_details() {
        let mut state = ChunkState::for_model(true, &ModelId::new("deepseek/r1"))
            .with_provider_context("openrouter", true, None);
        let events = state
            .consume(&json!({
                "choices": [{
                    "delta": {
                        "reasoning_details": [
                            {"type": "reasoning.text", "text": "part1", "index": 0},
                            {"type": "reasoning.text", "text": " part2", "signature": "sig1", "index": 0}
                        ],
                        "content": "answer"
                    },
                    "usage": {
                        "prompt_tokens": 100,
                        "completion_tokens": 20,
                        "cost": 0.0123,
                        "is_byok": false
                    },
                    "finish_reason": "stop",
                    "native_finish_reason": "END_TURN"
                }]
            }))
            .unwrap();
        let thinking_sig = events
            .iter()
            .find_map(|event| match event {
                StreamEvent::ThinkingEnd {
                    thinking_signature, ..
                } => thinking_signature.clone(),
                _ => None,
            })
            .unwrap();
        let parsed: Value = serde_json::from_str(&thinking_sig).unwrap();
        assert_eq!(parsed[0]["text"], "part1 part2");
        assert_eq!(parsed[0]["signature"], "sig1");
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Metadata { patch } if patch.raw_stop_reason.as_deref() == Some("stop.END_TURN")
        )));
        let done = state.finish().unwrap();
        assert!(matches!(
            done.last(),
            Some(StreamEvent::Done { usage, .. })
                if usage.cost.total_from_provider == Some(true)
                    && (usage.cost.total - 0.0123).abs() < 1e-9
        ));

        // OpenRouter empty stop with MALFORMED_RESPONSE becomes an error
        let mut empty = ChunkState::for_model(true, &ModelId::new("google/gemini-2.5"))
            .with_provider_context("openrouter", true, None);
        empty
            .consume(&json!({
                "choices": [{
                    "delta": {},
                    "finish_reason": "stop",
                    "native_finish_reason": "MALFORMED_RESPONSE"
                }]
            }))
            .unwrap();
        assert!(empty.finish().is_err());

        // network_error finish_reason becomes a failure
        let mut net_err = ChunkState::default();
        net_err
            .consume(&json!({
                "choices": [{"delta": {"content": "hi"}, "finish_reason": "network_error"}]
            }))
            .unwrap();
        assert!(net_err.finish().is_err());
    }
}
