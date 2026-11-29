use std::collections::BTreeMap;

use pi_core::{ModelId, ResponseMetadataPatch, StopReason, StreamEvent, ToolCallId, Usage};
use pi_plugin::ProviderError;
use serde_json::Value;

#[allow(dead_code)] // Private Stage 2 adapter; production wiring is deferred to Task 11.
mod raw_payload_adapter {
    use std::time::{Duration, Instant};

    use pi_core::json::{JsonBudget, JsonDocument, JsonError, JsonPolicy};

    const MIB: u64 = 1024 * 1024;
    static STREAM_ITEM: JsonPolicy = JsonPolicy::new(
        "provider.raw.openai-stream.item",
        128 * MIB,
        0,
        Duration::from_secs(30),
    );

    pub(super) struct RawStreamItem(JsonDocument);

    impl RawStreamItem {
        pub(super) fn admit(
            bytes: Vec<u8>,
            inherited_deadline: Option<Instant>,
        ) -> Result<Self, JsonError> {
            let mut budget = JsonBudget::start(&STREAM_ITEM, inherited_deadline)?;
            Ok(Self(JsonDocument::parse_owned(bytes, &mut budget)?))
        }

        pub(super) fn as_bytes(&self) -> &[u8] {
            self.0.as_document_bytes()
        }
    }
}

pub(crate) struct ChunkState {
    text_index: Option<usize>,
    thinking_index: Option<usize>,
    tools: BTreeMap<usize, usize>,
    grammar_properties: BTreeMap<String, String>,
    grammar_calls: BTreeMap<usize, (String, pi_provider::GrammarInputBuffer)>,
    next_index: usize,
    reason: Option<StopReason>,
    thinking_signature: Option<String>,
    usage: Usage,
    closed: bool,
    supports_finish_reason: bool,
    saw_finish_reason: bool,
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
            tools: BTreeMap::new(),
            grammar_properties: BTreeMap::new(),
            grammar_calls: BTreeMap::new(),
            next_index: 0,
            reason: None,
            thinking_signature: None,
            usage: Usage::default(),
            closed: false,
            supports_finish_reason,
            saw_finish_reason: false,
            requested_model: None,
            response_id: None,
            response_model: None,
        }
    }

    pub(crate) fn with_grammar(mut self, properties: BTreeMap<String, String>) -> Self {
        self.grammar_properties = properties;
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
        if let Some(usage) = chunk.get("usage").filter(|value| !value.is_null()) {
            self.usage = parse_usage(usage);
            events.push(StreamEvent::Metadata {
                patch: ResponseMetadataPatch {
                    usage: Some(self.usage.clone()),
                    ..Default::default()
                },
            });
        }
        if let Some(message) = chunk.pointer("/error/message").and_then(Value::as_str) {
            return Err(ProviderError::Failure(message.to_string()));
        }
        let Some(choice) = chunk.pointer("/choices/0") else {
            return Ok(events);
        };
        let delta = choice.get("delta").unwrap_or(&Value::Null);
        let reasoning = ["reasoning_content", "reasoning", "reasoning_text"]
            .into_iter()
            .find_map(|field| {
                delta
                    .get(field)
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(|value| (field, value))
            });
        if let Some((field, value)) = reasoning {
            self.thinking_signature
                .get_or_insert_with(|| field.to_string());
            let index = *self.thinking_index.get_or_insert_with(|| {
                let index = self.next_index;
                self.next_index += 1;
                events.push(StreamEvent::ThinkingStart {
                    content_index: index,
                });
                index
            });
            events.push(StreamEvent::ThinkingDelta {
                content_index: index,
                delta: value.to_string(),
            });
        }
        if let Some(value) = delta
            .get("content")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        {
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
                let source = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let custom = call.get("custom");
                if !self.tools.contains_key(&source) {
                    let name = custom
                        .and_then(|custom| custom["name"].as_str())
                        .or_else(|| call.pointer("/function/name").and_then(Value::as_str))
                        .unwrap_or_default();
                    if custom.is_some() || call["type"] == "custom" {
                        let property = self.grammar_properties.get(name).ok_or_else(|| {
                            ProviderError::Protocol(format!(
                                "Received custom tool call for unconfigured grammar tool {name}"
                            ))
                        })?;
                        self.grammar_calls.insert(
                            source,
                            (property.clone(), pi_provider::GrammarInputBuffer::default()),
                        );
                    }
                    let index = self.next_index;
                    self.next_index += 1;
                    events.push(StreamEvent::ToolCallStart {
                        content_index: index,
                        id: ToolCallId::new(
                            call.get("id").and_then(Value::as_str).unwrap_or_default(),
                        ),
                        name: name.to_string(),
                    });
                    self.tools.insert(source, index);
                }
                if let Some((property, buffer)) = self.grammar_calls.get_mut(&source) {
                    if let Some(input) = custom.and_then(|custom| custom["input"].as_str())
                        && let Some(delta) = buffer
                            .append(property, input)
                            .map_err(ProviderError::Protocol)?
                    {
                        events.push(StreamEvent::ToolCallDelta {
                            content_index: self.tools[&source],
                            arguments_delta: delta,
                        });
                    }
                    continue;
                }
                if let Some(value) = call
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                {
                    events.push(StreamEvent::ToolCallDelta {
                        content_index: self.tools[&source],
                        arguments_delta: value.to_string(),
                    });
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.saw_finish_reason = true;
            self.reason = Some(match reason {
                "length" => StopReason::Length,
                "tool_calls" | "function_call" => StopReason::ToolUse,
                "content_filter" | "error" => StopReason::Error,
                _ => StopReason::Stop,
            });
            events.push(StreamEvent::Metadata {
                patch: ResponseMetadataPatch {
                    raw_stop_reason: Some(reason.to_string()),
                    ..ResponseMetadataPatch::default()
                },
            });
            events.extend(self.close()?);
        }
        Ok(events)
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
                thinking_signature: self.thinking_signature.take(),
            });
        }
        if let Some(index) = self.text_index {
            events.push(StreamEvent::TextEnd {
                content_index: index,
                text_signature: None,
            });
        }
        for (source, index) in &self.tools {
            if let Some((property, buffer)) = self.grammar_calls.get_mut(source)
                && let Some(delta) = buffer
                    .close(property, None)
                    .map_err(ProviderError::Protocol)?
            {
                events.push(StreamEvent::ToolCallDelta {
                    content_index: *index,
                    arguments_delta: delta,
                });
            }
            events.push(StreamEvent::ToolCallEnd {
                content_index: *index,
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
        let mut events = self.close()?;
        events.push(StreamEvent::Done {
            reason: self.reason.unwrap_or(StopReason::Stop),
            usage: self.usage.clone(),
        });
        Ok(events)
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
}
