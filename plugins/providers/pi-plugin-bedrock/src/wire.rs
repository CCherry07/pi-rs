use std::collections::HashMap;

use async_stream::stream;
use base64::Engine;
use futures::StreamExt;
use pi_core::{
    AbortSignal, ContentBlock, ContentMetadata, Environment, Message, ModelCost, ModelSpec,
    ProviderId, ResponseMetadata, ResponseMetadataPatch, StopReason, StreamEvent, ThinkingLevel,
    ToolCallId, Usage,
};
use pi_plugin::{CacheRetention, ProviderError, ProviderRequest, ProviderStream};
use pi_provider::{
    TransformTarget, clamp_thinking_budget_to_answer_room, resolve_cache_retention,
    split_error_tool_result_images, thinking_budget_for_level, transform_messages,
};
use pi_utils::time::unix_timestamp_ms as now_ms;
use serde_json::{Map, Value, json};

pub(crate) mod raw_payload_adapter {
    use std::sync::Arc;

    use pi_core::json::parse_raw_value;
    use pi_plugin::ProviderError;
    use serde_json::value::RawValue;

    pub(crate) fn build_request(encoded: Vec<u8>) -> Result<Arc<RawValue>, ProviderError> {
        parse_raw_value(&encoded).map_err(|error| ProviderError::Protocol(error.to_string()))
    }
}

use crate::BEDROCK_CONVERSE_STREAM_API;
use crate::eventstream::{EventFrame, EventStreamDecoder};

const EMPTY_TEXT_PLACEHOLDER: &str = "<empty>";
const REDACTED_THINKING_PLACEHOLDER: &str = "[Reasoning redacted]";
const THINKING_BINDING_CONTROLS_BETA: &str = "thinking-binding-controls-2026-08-01";
const BEDROCK_DATA_RETENTION_DOCS_URL: &str =
    "https://docs.aws.amazon.com/bedrock/latest/userguide/data-retention.html";

#[cfg(test)]
pub fn request_body(request: &ProviderRequest) -> Result<Value, ProviderError> {
    request_body_with_context(request, None, None, false)
}

pub(crate) fn request_body_with_context(
    request: &ProviderRequest,
    region: Option<&str>,
    env: Option<&Environment>,
    force_cache: bool,
) -> Result<Value, ProviderError> {
    let model = request.model_spec.as_ref();
    let retention = resolve_cache_retention(request.cache_retention, env);
    let caching = retention != CacheRetention::None
        && model.is_some_and(|model| supports_prompt_caching(model, env, force_cache));
    let mut body = Map::new();
    body.insert(
        "messages".to_string(),
        Value::Array(project_messages(request, retention, caching)),
    );
    let system_prompt = pi_core::SystemMessage::fold(&request.system_prompt, &request.messages);
    if !system_prompt.is_empty() {
        let mut system = vec![json!({"text": system_prompt})];
        if caching {
            system.push(cache_point(retention));
        }
        body.insert("system".to_string(), Value::Array(system));
    }

    let mut inference = Map::new();
    let max_tokens = request.max_output_tokens.or_else(|| {
        model
            .filter(|model| is_anthropic_claude(model))
            .map(|model| model.max_tokens)
    });
    if let Some(max_tokens) = max_tokens {
        inference.insert("maxTokens".to_string(), json!(max_tokens));
    }
    if let Some(temperature) = request.sampling_params.get("temperature") {
        inference.insert("temperature".to_string(), raw_value(temperature)?);
    }
    if let Some(top_p) = request
        .sampling_params
        .get("topP")
        .or_else(|| request.sampling_params.get("top_p"))
    {
        inference.insert("topP".to_string(), raw_value(top_p)?);
    }
    if let Some(stop_sequences) = request
        .sampling_params
        .get("stopSequences")
        .or_else(|| request.sampling_params.get("stop_sequences"))
    {
        inference.insert("stopSequences".to_string(), raw_value(stop_sequences)?);
    }
    if !inference.is_empty() {
        body.insert("inferenceConfig".to_string(), Value::Object(inference));
    }

    if !request.tools.is_empty() {
        let supports = request
            .model_spec
            .as_ref()
            .and_then(|model| model.compat.as_ref())
            .and_then(|compat| serde_json::from_str::<Value>(compat.get()).ok())
            .and_then(|compat| compat["supportsStrictMode"].as_bool())
            .unwrap_or(false);
        let tools = request.tools.iter().map(|tool| {
            let strict=pi_provider::resolve_json_schema_sampling(tool,supports).map_err(ProviderError::Protocol)?;
            let parameters=raw_value(&tool.parameters)?;
            let mut spec=json!({"name":tool.name,"description":tool.description,"inputSchema":{"json":sanitize_document(strict.clone().unwrap_or(parameters))}});
            if strict.is_some(){spec["strict"]=json!(true);}
            Ok(json!({"toolSpec":spec}))
        }).collect::<Result<Vec<_>,ProviderError>>()?;
        body.insert("toolConfig".to_string(), json!({"tools": tools}));
    }

    if let Some(fields) = additional_model_fields(request, region) {
        body.insert("additionalModelRequestFields".to_string(), fields);
    }
    if let Some(metadata) = request
        .sampling_params
        .get("requestMetadata")
        .or_else(|| request.sampling_params.get("request_metadata"))
    {
        body.insert("requestMetadata".to_string(), raw_value(metadata)?);
    }
    Ok(Value::Object(body))
}

fn cache_point(retention: CacheRetention) -> Value {
    let mut point = json!({"cachePoint": {"type": "default"}});
    if retention == CacheRetention::Long {
        point["cachePoint"]["ttl"] = json!("1h");
    }
    point
}

fn supports_reasoning_replay(model: Option<&ModelSpec>) -> bool {
    model
        .and_then(|model| model.compat.as_ref())
        .and_then(|compat| serde_json::from_str::<Value>(compat.get()).ok())
        .and_then(|compat| compat["supportsReasoningReplay"].as_bool())
        .unwrap_or(true)
}

fn project_messages(
    request: &ProviderRequest,
    retention: CacheRetention,
    caching: bool,
) -> Vec<Value> {
    let model = request.model_spec.as_ref();
    let is_claude = model.is_some_and(is_anthropic_claude);
    let replay_reasoning = supports_reasoning_replay(model);
    let target_provider = model.map_or(crate::AMAZON_BEDROCK_PROVIDER_ID, |m| m.provider.as_str());
    let target = TransformTarget::from_request(
        target_provider,
        BEDROCK_CONVERSE_STREAM_API,
        &request.model,
        model,
    );
    let transformed = transform_messages(
        &request.messages,
        target,
        Some(|id: &str, _: &pi_core::AssistantMessage| normalize_tool_call_id(id)),
    );
    let mut messages = Vec::new();
    let mut pending_tool_results = Vec::new();
    let mut pending_error_images = Vec::new();
    for original in &transformed {
        // Folded instructions are transparent to result grouping.
        if matches!(original, Message::System(_)) {
            continue;
        }
        let message = original.clone().into_provider_message();
        if !matches!(message, Message::ToolResult(_)) && !pending_tool_results.is_empty() {
            let mut combined = std::mem::take(&mut pending_tool_results);
            combined.append(&mut pending_error_images);
            push_message(&mut messages, "user", combined);
        }
        match message {
            Message::System(_) => continue,
            Message::User(message) => {
                let mut content = project_user_content(&message.content);
                if content.is_empty() {
                    content.push(json!({"text": EMPTY_TEXT_PLACEHOLDER}));
                }
                push_message(&mut messages, "user", content);
            }
            Message::Assistant(message) => {
                let mut content = Vec::new();
                for block in &message.content {
                    match block {
                        ContentBlock::Text(text) if !text.text.trim().is_empty() => {
                            content.push(json!({"text": text.text}));
                        }
                        ContentBlock::Thinking(thinking) => {
                            if !replay_reasoning {
                                continue;
                            }
                            if thinking.redacted == Some(true) {
                                if let Some(signature) = thinking
                                    .thinking_signature
                                    .as_deref()
                                    .filter(|value| !value.trim().is_empty())
                                {
                                    content.push(json!({
                                        "reasoningContent": {"redactedContent": signature}
                                    }));
                                }
                            } else if !thinking.thinking.trim().is_empty() {
                                if is_claude {
                                    if let Some(signature) = thinking
                                        .thinking_signature
                                        .as_deref()
                                        .filter(|value| !value.trim().is_empty())
                                    {
                                        content.push(json!({
                                            "reasoningContent": {"reasoningText": {
                                                "text": thinking.thinking,
                                                "signature": signature
                                            }}
                                        }));
                                    } else {
                                        content.push(json!({"text": thinking.thinking}));
                                    }
                                } else {
                                    content.push(json!({
                                        "reasoningContent": {"reasoningText": {
                                            "text": thinking.thinking
                                        }}
                                    }));
                                }
                            }
                        }
                        ContentBlock::ToolCall(call) => {
                            content.push(json!({"toolUse": {
                                "toolUseId": normalize_tool_call_id(call.id.as_str()),
                                "name": call.name,
                                "input": sanitize_document(
                                    raw_value(&call.arguments)
                                        .expect("tool arguments contain validated JSON")
                                )
                            }}));
                        }
                        ContentBlock::Text(_) | ContentBlock::Image(_) => {}
                    }
                }
                if !content.is_empty() {
                    push_message(&mut messages, "assistant", content);
                }
            }
            Message::ToolResult(message) => {
                let split = if is_claude {
                    split_error_tool_result_images(&message)
                } else {
                    None
                };
                let mut content = if let Some(ref split) = split {
                    project_user_content(&split.content)
                } else {
                    project_user_content(&message.content)
                };
                if content.is_empty() {
                    content.push(json!({"text": EMPTY_TEXT_PLACEHOLDER}));
                }
                pending_tool_results.push(json!({"toolResult": {
                    "toolUseId": normalize_tool_call_id(message.tool_call_id.as_str()),
                    "content": content,
                    "status": if message.is_error { "error" } else { "success" }
                }}));
                if let Some(split) = split {
                    pending_error_images.push(json!({"text": split.caption}));
                    for image in split.images {
                        if let Some(format) = image_format(&image.mime_type) {
                            pending_error_images.push(json!({"image": {
                                "format": format,
                                "source": {"bytes": image.data}
                            }}));
                        }
                    }
                }
            }
            Message::Custom(_) => unreachable!("custom messages project to user messages"),
        }
    }
    if !pending_tool_results.is_empty() {
        let mut combined = std::mem::take(&mut pending_tool_results);
        combined.append(&mut pending_error_images);
        push_message(&mut messages, "user", combined);
    }
    if caching
        && let Some(last_user) = messages
            .iter_mut()
            .rev()
            .find(|message| message["role"] == "user")
        && let Some(content) = last_user["content"].as_array_mut()
    {
        content.push(cache_point(retention));
    }
    messages
}

fn project_user_content(blocks: &[ContentBlock]) -> Vec<Value> {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) if !text.text.trim().is_empty() => {
                Some(json!({"text": text.text}))
            }
            ContentBlock::Image(image) => image_format(&image.mime_type).map(|format| {
                json!({"image": {
                    "format": format,
                    "source": {"bytes": image.data}
                }})
            }),
            _ => None,
        })
        .collect()
}

fn push_message(messages: &mut Vec<Value>, role: &str, mut content: Vec<Value>) {
    if let Some(last) = messages.last_mut()
        && last["role"] == role
        && let Some(existing) = last["content"].as_array_mut()
    {
        existing.append(&mut content);
        return;
    }
    messages.push(json!({"role": role, "content": content}));
}

fn image_format(mime_type: &str) -> Option<&'static str> {
    match mime_type {
        "image/jpeg" | "image/jpg" => Some("jpeg"),
        "image/png" => Some("png"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

fn normalize_tool_call_id(id: &str) -> String {
    id.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

fn sanitize_document(value: Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.into_iter().map(sanitize_document).collect()),
        Value::Object(values) => Value::Object(
            values
                .into_iter()
                .filter(|(name, _)| !name.is_empty())
                .map(|(name, value)| (name, sanitize_document(value)))
                .collect(),
        ),
        value => value,
    }
}

fn raw_value(value: &serde_json::value::RawValue) -> Result<Value, ProviderError> {
    serde_json::from_str(value.get()).map_err(|error| ProviderError::Protocol(error.to_string()))
}

fn model_match_candidates(model: &ModelSpec) -> [String; 2] {
    let combined = format!("{} {}", model.id, model.name).to_ascii_lowercase();
    let normalized = combined.replace([' ', '_', '.', ':'], "-");
    [combined, normalized]
}

fn is_govcloud_target(model: &ModelSpec, region: Option<&str>) -> bool {
    if region.is_some_and(|r| r.to_ascii_lowercase().starts_with("us-gov-")) {
        return true;
    }
    let id = model.id.as_str().to_ascii_lowercase();
    id.starts_with("us-gov.") || id.starts_with("arn:aws-us-gov:")
}

fn additional_model_fields(request: &ProviderRequest, region: Option<&str>) -> Option<Value> {
    let model = request.model_spec.as_ref()?;
    if !model.reasoning {
        return None;
    }
    let candidates = model_match_candidates(model);
    let is_claude = is_anthropic_claude(model);
    let is_openai_gpt = candidates.iter().any(|s| s.contains("gpt-"));

    if !is_claude && !is_openai_gpt {
        // Other families (Kimi K3, GLM 5.3) use thinkingLevelMap -> flat reasoning_effort (including "off").
        let effort = model
            .thinking_level_map
            .get(request.thinking_level.as_str())
            .and_then(|value| value.as_deref())?;
        return Some(json!({"reasoning_effort": effort}));
    }

    if request.thinking_level == ThinkingLevel::Off {
        return None;
    }

    if is_claude {
        let is_govcloud = is_govcloud_target(model, region);
        let display = (!is_govcloud).then(|| {
            request
                .thinking_display
                .as_deref()
                .unwrap_or("summarized")
                .to_string()
        });
        let use_block_binding = !is_govcloud && supports_thinking_block_binding(model);

        if supports_adaptive_thinking(model) {
            let effort = if request.thinking_level == ThinkingLevel::XHigh
                && supports_native_xhigh_effort(model)
            {
                "xhigh".to_string()
            } else {
                model
                    .thinking_level_map
                    .get(request.thinking_level.as_str())
                    .and_then(Clone::clone)
                    .unwrap_or_else(|| match request.thinking_level {
                        ThinkingLevel::Minimal | ThinkingLevel::Low => "low".to_string(),
                        ThinkingLevel::Medium => "medium".to_string(),
                        ThinkingLevel::High | ThinkingLevel::XHigh | ThinkingLevel::Max => {
                            "high".to_string()
                        }
                        ThinkingLevel::Off => "low".to_string(),
                    })
            };
            let mut thinking = json!({"type": "adaptive"});
            if let Some(display) = display {
                thinking["display"] = json!(display);
            }
            if use_block_binding {
                thinking["block_binding"] = json!({"prefix_mismatch_behavior": "drop_block"});
            }
            let mut fields = json!({
                "thinking": thinking,
                "output_config": {"effort": effort}
            });
            if use_block_binding {
                fields["anthropic_beta"] = json!([THINKING_BINDING_CONTROLS_BETA]);
            }
            return Some(fields);
        }

        let raw_budget =
            thinking_budget_for_level(request.thinking_level, request.thinking_budgets.as_ref());
        let ceiling = request.max_output_tokens.unwrap_or(model.max_tokens);
        // Unlike Anthropic Messages, Bedrock preserves an explicitly clamped zero.
        let budget = clamp_thinking_budget_to_answer_room(raw_budget, ceiling);
        let mut thinking = json!({
            "type": "enabled",
            "budget_tokens": budget
        });
        if let Some(display) = display {
            thinking["display"] = json!(display);
        }
        return Some(json!({
            "thinking": thinking,
            "anthropic_beta": ["interleaved-thinking-2025-05-14"]
        }));
    }

    if candidates.iter().any(|s| s.contains("gpt-oss")) {
        let effort = match request.thinking_level {
            ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High | ThinkingLevel::XHigh | ThinkingLevel::Max => "high",
            ThinkingLevel::Off => return None,
        };
        return Some(json!({"reasoning_effort": effort}));
    }

    let effort = model
        .thinking_level_map
        .get(request.thinking_level.as_str())
        .and_then(|value| value.as_deref())
        .unwrap_or(match request.thinking_level {
            ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
            ThinkingLevel::XHigh => "xhigh",
            ThinkingLevel::Max => "max",
            ThinkingLevel::Off => return None,
        });
    Some(json!({"reasoning": {"effort": effort}}))
}

fn is_anthropic_claude(model: &ModelSpec) -> bool {
    let id = model.id.as_str().to_ascii_lowercase();
    let name = model.name.to_ascii_lowercase();
    id.contains("anthropic.claude")
        || id.contains("anthropic/claude")
        || name.contains("anthropic.claude")
        || name.contains("anthropic/claude")
        || name.contains("claude")
}

fn supports_prompt_caching(
    model: &ModelSpec,
    env: Option<&Environment>,
    force_cache: bool,
) -> bool {
    let candidates = model_match_candidates(model);
    let has_claude_ref = candidates.iter().any(|s| s.contains("claude"));
    if !has_claude_ref {
        return force_cache
            || pi_provider::lookup_provider_env(env, "AWS_BEDROCK_FORCE_CACHE").as_deref()
                == Some("1");
    }
    candidates.iter().any(|candidate| {
        candidate.contains("fable-5")
            || candidate.contains("opus-5")
            || candidate.contains("sonnet-5")
            || candidate.contains("haiku-5")
            || candidate.contains("-4-")
            || candidate.contains("claude-haiku-4")
            || candidate.contains("claude-opus-4")
            || candidate.contains("claude-sonnet-4")
            || candidate.contains("claude-3-7-sonnet")
            || candidate.contains("claude-3-5-haiku")
    })
}

fn supports_adaptive_thinking(model: &ModelSpec) -> bool {
    let candidates = model_match_candidates(model);
    [
        "opus-4-6",
        "opus-4-7",
        "opus-4-8",
        "opus-5",
        "sonnet-4-6",
        "sonnet-5",
        "haiku-5",
        "fable-5",
    ]
    .iter()
    .any(|value| candidates.iter().any(|candidate| candidate.contains(value)))
}

fn supports_native_xhigh_effort(model: &ModelSpec) -> bool {
    let candidates = model_match_candidates(model);
    [
        "opus-4-7", "opus-4-8", "opus-5", "sonnet-5", "haiku-5", "fable-5",
    ]
    .iter()
    .any(|value| candidates.iter().any(|candidate| candidate.contains(value)))
}

fn supports_thinking_block_binding(model: &ModelSpec) -> bool {
    supports_native_xhigh_effort(model)
}

pub fn stream_response(
    provider: ProviderId,
    model: pi_core::ModelId,
    cost: ModelCost,
    mut body: pi_provider::HttpBodyStream,
    signal: AbortSignal,
) -> ProviderStream {
    Box::pin(stream! {
        yield Ok(StreamEvent::Start {
            metadata: ResponseMetadata::new(
                provider,
                model,
                BEDROCK_CONVERSE_STREAM_API,
                now_ms(),
            ),
        });
        let mut decoder = EventStreamDecoder::default();
        let mut state = BedrockStreamState::new(cost);
        loop {
            let next = tokio::select! {
                _ = signal.wait() => {
                    yield Err(ProviderError::Aborted);
                    return;
                }
                next = body.next() => next,
            };
            match next {
                Some(Ok(bytes)) => {
                    let frames = match decoder.push(&bytes) {
                        Ok(frames) => frames,
                        Err(error) => {
                            yield Err(ProviderError::Protocol(error));
                            return;
                        }
                    };
                    for frame in frames {
                        match state.consume(frame) {
                            Ok(events) => {
                                let done = events.iter().any(|event| matches!(event, StreamEvent::Done { .. }));
                                for event in events {
                                    yield Ok(event);
                                }
                                if done {
                                    return;
                                }
                            }
                            Err(error) => {
                                yield Err(error);
                                return;
                            }
                        }
                    }
                }
                Some(Err(error)) => {
                    yield Err(map_transport_error(error));
                    return;
                }
                None => {
                    if let Err(error) = decoder.finish() {
                        yield Err(ProviderError::Protocol(error));
                        return;
                    }
                    match state.finish() {
                        Ok(events) => for event in events { yield Ok(event); },
                        Err(error) => yield Err(error),
                    }
                    return;
                }
            }
        }
    })
}

struct BedrockStreamState {
    blocks: HashMap<u64, StreamingBlock>,
    next_content_index: usize,
    stop_reason: Option<StopReason>,
    usage: Option<Usage>,
    cost: ModelCost,
    done: bool,
}

enum StreamingBlock {
    Text {
        content_index: usize,
    },
    Thinking {
        content_index: usize,
        signature: String,
        redacted: Vec<u8>,
        marked_redacted: bool,
    },
    Tool {
        content_index: usize,
    },
}

impl BedrockStreamState {
    fn new(cost: ModelCost) -> Self {
        Self {
            blocks: HashMap::new(),
            next_content_index: 0,
            stop_reason: None,
            usage: None,
            cost,
            done: false,
        }
    }

    fn consume(&mut self, frame: EventFrame) -> Result<Vec<StreamEvent>, ProviderError> {
        let message_type = frame
            .headers
            .get(":message-type")
            .map(String::as_str)
            .unwrap_or("event");
        if message_type != "event" {
            return Err(ProviderError::Failure(exception_message(&frame)));
        }
        let event_type = frame
            .headers
            .get(":event-type")
            .ok_or_else(|| ProviderError::Protocol("Bedrock event has no :event-type".to_string()))?
            .as_str();
        let value: Value = serde_json::from_slice(&frame.payload).map_err(|error| {
            ProviderError::Protocol(format!("invalid Bedrock {event_type} payload: {error}"))
        })?;
        let mut events = Vec::new();
        match event_type {
            "messageStart" => {
                if value
                    .get("role")
                    .and_then(Value::as_str)
                    .is_some_and(|role| role != "assistant")
                {
                    return Err(ProviderError::Protocol(
                        "Bedrock response started with a non-assistant role".to_string(),
                    ));
                }
            }
            "contentBlockStart" => self.content_block_start(&value, &mut events)?,
            "contentBlockDelta" => self.content_block_delta(&value, &mut events)?,
            "contentBlockStop" => self.content_block_stop(&value, &mut events)?,
            "messageStop" => {
                let raw = value
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                self.stop_reason = Some(map_stop_reason(raw)?);
                events.push(StreamEvent::Metadata {
                    patch: ResponseMetadataPatch {
                        raw_stop_reason: Some(raw.to_string()),
                        ..ResponseMetadataPatch::default()
                    },
                });
            }
            "metadata" => {
                self.usage = Some(parse_usage(&value));
            }
            exception if exception.ends_with("Exception") => {
                return Err(ProviderError::Failure(payload_error(exception, &value)));
            }
            _ => {}
        }
        if self.stop_reason.is_some() && self.usage.is_some() {
            events.extend(self.finish()?);
        }
        Ok(events)
    }

    fn content_block_start(
        &mut self,
        value: &Value,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), ProviderError> {
        let block_index = block_index(value)?;
        let Some(tool) = value.pointer("/start/toolUse") else {
            return Ok(());
        };
        let id = tool
            .get("toolUseId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
        let content_index = self.allocate_content_index();
        self.blocks
            .insert(block_index, StreamingBlock::Tool { content_index });
        events.push(StreamEvent::ToolCallStart {
            content_index,
            id: ToolCallId::new(id),
            name: name.to_string(),
        });
        Ok(())
    }

    fn content_block_delta(
        &mut self,
        value: &Value,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), ProviderError> {
        let block_index = block_index(value)?;
        if let Some(text) = value.pointer("/delta/text").and_then(Value::as_str) {
            let content_index = self.ensure_text(block_index, events);
            events.push(StreamEvent::TextDelta {
                content_index,
                delta: text.to_string(),
            });
        }
        if let Some(input) = value
            .pointer("/delta/toolUse/input")
            .and_then(Value::as_str)
        {
            let content_index = match self.blocks.get(&block_index) {
                Some(StreamingBlock::Tool { content_index }) => *content_index,
                _ => {
                    return Err(ProviderError::Protocol(format!(
                        "Bedrock tool delta for unknown block {block_index}"
                    )));
                }
            };
            events.push(StreamEvent::ToolCallDelta {
                content_index,
                arguments_delta: input.to_string(),
            });
        }
        let reasoning = value.pointer("/delta/reasoningContent");
        if let Some(reasoning) = reasoning {
            let content_index = self.ensure_thinking(block_index, events);
            if let Some(text) = reasoning.get("text").and_then(Value::as_str) {
                events.push(StreamEvent::ThinkingDelta {
                    content_index,
                    delta: text.to_string(),
                });
            }
            if let Some(signature) = reasoning.get("signature").and_then(Value::as_str)
                && let Some(StreamingBlock::Thinking {
                    signature: current, ..
                }) = self.blocks.get_mut(&block_index)
            {
                current.push_str(signature);
            }
            if let Some(redacted) = reasoning.get("redactedContent").and_then(Value::as_str) {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(redacted)
                    .map_err(|error| {
                        ProviderError::Protocol(format!(
                            "invalid Bedrock redacted reasoning: {error}"
                        ))
                    })?;
                if let Some(StreamingBlock::Thinking {
                    redacted: current,
                    marked_redacted,
                    ..
                }) = self.blocks.get_mut(&block_index)
                {
                    if !*marked_redacted {
                        *marked_redacted = true;
                        events.push(StreamEvent::ContentMetadata {
                            content_index,
                            metadata: ContentMetadata::Thinking {
                                redacted: Some(true),
                            },
                        });
                        events.push(StreamEvent::ThinkingDelta {
                            content_index,
                            delta: REDACTED_THINKING_PLACEHOLDER.to_string(),
                        });
                    }
                    current.extend_from_slice(&decoded);
                }
            }
        }
        Ok(())
    }

    fn content_block_stop(
        &mut self,
        value: &Value,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), ProviderError> {
        let block_index = block_index(value)?;
        let Some(block) = self.blocks.remove(&block_index) else {
            return Ok(());
        };
        events.push(end_event(block));
        Ok(())
    }

    fn ensure_text(&mut self, block_index: u64, events: &mut Vec<StreamEvent>) -> usize {
        if let Some(StreamingBlock::Text { content_index }) = self.blocks.get(&block_index) {
            return *content_index;
        }
        let content_index = self.allocate_content_index();
        self.blocks
            .insert(block_index, StreamingBlock::Text { content_index });
        events.push(StreamEvent::TextStart { content_index });
        content_index
    }

    fn ensure_thinking(&mut self, block_index: u64, events: &mut Vec<StreamEvent>) -> usize {
        if let Some(StreamingBlock::Thinking { content_index, .. }) = self.blocks.get(&block_index)
        {
            return *content_index;
        }
        let content_index = self.allocate_content_index();
        self.blocks.insert(
            block_index,
            StreamingBlock::Thinking {
                content_index,
                signature: String::new(),
                redacted: Vec::new(),
                marked_redacted: false,
            },
        );
        events.push(StreamEvent::ThinkingStart { content_index });
        content_index
    }

    fn allocate_content_index(&mut self) -> usize {
        let index = self.next_content_index;
        self.next_content_index = self.next_content_index.saturating_add(1);
        index
    }

    fn finish(&mut self) -> Result<Vec<StreamEvent>, ProviderError> {
        if self.done {
            return Ok(Vec::new());
        }
        let reason = self.stop_reason.ok_or_else(|| {
            ProviderError::Protocol("Bedrock stream ended without a stop reason".to_string())
        })?;
        let mut events = self
            .blocks
            .drain()
            .map(|(_, block)| end_event(block))
            .collect::<Vec<_>>();
        let mut usage = self.usage.take().unwrap_or_default();
        usage.cost = self.cost.calculate(&usage);
        events.push(StreamEvent::Done { reason, usage });
        self.done = true;
        Ok(events)
    }
}

fn end_event(block: StreamingBlock) -> StreamEvent {
    match block {
        StreamingBlock::Text { content_index } => StreamEvent::TextEnd {
            content_index,
            text_signature: None,
        },
        StreamingBlock::Thinking {
            content_index,
            signature,
            redacted,
            ..
        } => {
            let signature = if redacted.is_empty() {
                (!signature.is_empty()).then_some(signature)
            } else {
                Some(base64::engine::general_purpose::STANDARD.encode(redacted))
            };
            StreamEvent::ThinkingEnd {
                content_index,
                thinking_signature: signature,
            }
        }
        StreamingBlock::Tool { content_index } => StreamEvent::ToolCallEnd {
            content_index,
            thought_signature: None,
        },
    }
}

fn block_index(value: &Value) -> Result<u64, ProviderError> {
    value
        .get("contentBlockIndex")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            ProviderError::Protocol("Bedrock content event has no block index".to_string())
        })
}

fn parse_usage(value: &Value) -> Usage {
    let usage = value.get("usage").unwrap_or(&Value::Null);
    let input = number(usage, "inputTokens");
    let output = number(usage, "outputTokens");
    let cache_write_1h = usage
        .get("cacheDetails")
        .and_then(Value::as_array)
        .map(|details| {
            details
                .iter()
                .filter(|detail| detail.get("ttl").and_then(Value::as_str) == Some("1h"))
                .map(|detail| number(detail, "inputTokens"))
                .sum()
        });
    Usage {
        input,
        output,
        cache_read: number(usage, "cacheReadInputTokens"),
        cache_write: number(usage, "cacheWriteInputTokens"),
        cache_write_1h,
        total_tokens: number(usage, "totalTokens").max(input.saturating_add(output)),
        ..Usage::default()
    }
}

fn number(value: &Value, name: &str) -> u64 {
    value.get(name).and_then(Value::as_u64).unwrap_or(0)
}

fn map_stop_reason(reason: &str) -> Result<StopReason, ProviderError> {
    match reason {
        "end_turn" | "stop_sequence" => Ok(StopReason::Stop),
        "max_tokens" | "model_context_window_exceeded" => Ok(StopReason::Length),
        "tool_use" => Ok(StopReason::ToolUse),
        other => Err(ProviderError::Failure(format!(
            "Provider stopped with: {other}"
        ))),
    }
}

fn exception_message(frame: &EventFrame) -> String {
    let kind = frame
        .headers
        .get(":exception-type")
        .or_else(|| frame.headers.get(":error-code"))
        .map(String::as_str)
        .unwrap_or("Bedrock stream exception");
    let value = serde_json::from_slice::<Value>(&frame.payload).unwrap_or(Value::Null);
    payload_error(kind, &value)
}

fn payload_error(kind: &str, value: &Value) -> String {
    let prefix = match kind {
        "InternalServerException" => "Internal server error",
        "ModelStreamErrorException" => "Model stream error",
        "ValidationException" => "Validation error",
        "ThrottlingException" => "Throttling error",
        "ServiceUnavailableException" => "Service unavailable",
        other => other,
    };
    let message = value
        .get("message")
        .or_else(|| value.get("Message"))
        .and_then(Value::as_str)
        .unwrap_or("unknown Bedrock error");
    let hint = if message.to_ascii_lowercase().contains("data retention mode") {
        format!(" See {BEDROCK_DATA_RETENTION_DOCS_URL} for supported data retention modes.")
    } else {
        String::new()
    };
    format!("{prefix}: {message}{hint}")
}

fn map_transport_error(error: pi_provider::TransportError) -> ProviderError {
    error.into_provider_error()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use pi_core::{ModelId, ThinkingBudgets, ToolSpec};

    use super::*;

    fn raw(value: &impl serde::Serialize) -> std::sync::Arc<serde_json::value::RawValue> {
        pi_core::json::parse_raw_value(&serde_json::to_vec(value).unwrap()).unwrap()
    }

    fn request() -> ProviderRequest {
        let mut model = ModelSpec::new(
            "amazon-bedrock",
            "anthropic.claude-sonnet-4-6",
            "Claude Sonnet 4.6",
            BEDROCK_CONVERSE_STREAM_API,
        );
        model.reasoning = true;
        model.max_tokens = 64_000;
        model.compat = Some(raw(&json!({"supportsStrictMode": true})));
        ProviderRequest {
            model: ModelId::new("anthropic.claude-sonnet-4-6"),
            model_spec: Some(model),
            system_prompt: "system".to_string(),
            messages: Vec::new(),
            tools: vec![ToolSpec {
                output_schema: None,
                constrained_sampling: None,
                name: "read".to_string(),
                label: "Read".to_string(),
                description: "Read a file".to_string(),
                parameters: raw(&json!({"type":"object","properties":{"path":{"type":"string"}}})),
                execution_mode: pi_core::ToolExecutionMode::Parallel,
                prompt_snippet: None,
                prompt_guidelines: Vec::new(),
            }],
            thinking_level: ThinkingLevel::High,
            thinking_budgets: Some(ThinkingBudgets {
                high: Some(12_000),
                ..ThinkingBudgets::default()
            }),
            max_output_tokens: Some(20_000),
            cache_retention: None,
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::from([("temperature".to_string(), raw(&json!(0.2)))]),
            session_id: None,
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        }
    }

    #[test]
    fn request_cache_override_disables_every_cache_point() {
        let mut request = request();
        request
            .messages
            .push(Message::User(pi_core::UserMessage::text("history", 1)));
        request.cache_retention = Some(pi_plugin::CacheRetention::None);
        assert!(
            !request_body(&request)
                .unwrap()
                .to_string()
                .contains("cachePoint")
        );
        request.cache_retention = Some(pi_plugin::CacheRetention::Long);
        let body = request_body(&request).unwrap();
        assert_eq!(body["system"][1]["cachePoint"]["ttl"], "1h");
        assert_eq!(body["messages"][0]["content"][1]["cachePoint"]["ttl"], "1h");
    }

    #[test]
    fn thinking_budget_respects_fitted_output_ceiling() {
        let mut req = request();
        req.model_spec.as_mut().unwrap().id = "anthropic.claude-3-7-sonnet".into();
        req.model_spec.as_mut().unwrap().name = "Claude 3.7 Sonnet".into();
        req.model = req.model_spec.as_ref().unwrap().id.clone();
        req.thinking_budgets = None;
        for (ceiling, expected) in [(20_000, 16_384), (4_096, 3_072), (1_024, 0), (1, 0)] {
            req.max_output_tokens = Some(ceiling);
            let body = request_body(&req).unwrap();
            assert_eq!(body["inferenceConfig"]["maxTokens"], ceiling);
            assert_eq!(
                body["additionalModelRequestFields"]["thinking"]["budget_tokens"],
                expected
            );
        }
        req.max_output_tokens = None;
        req.model_spec.as_mut().unwrap().max_tokens = 4_096;
        assert_eq!(
            request_body(&req).unwrap()["additionalModelRequestFields"]["thinking"]["budget_tokens"],
            3_072
        );
    }

    #[test]
    fn builds_converse_request_with_tools_cache_and_adaptive_thinking() {
        let body = request_body(&request()).unwrap();
        assert_eq!(body["system"][0]["text"], "system");
        assert_eq!(body["system"][1]["cachePoint"]["type"], "default");
        assert_eq!(body["inferenceConfig"]["maxTokens"], 20_000);
        assert_eq!(body["inferenceConfig"]["temperature"], 0.2);
        assert_eq!(body["toolConfig"]["tools"][0]["toolSpec"]["name"], "read");
        assert_eq!(
            body["additionalModelRequestFields"]["thinking"]["type"],
            "adaptive"
        );
        assert_eq!(
            body["additionalModelRequestFields"]["output_config"]["effort"],
            "high"
        );
    }

    #[test]
    fn bedrock_conformance_govcloud_block_binding_non_claude_reasoning_cache_details_and_error_images()
     {
        // Opus 4.7+ / Haiku 5 get block_binding + thinking-binding-controls beta outside GovCloud
        let mut req = request();
        req.model_spec.as_mut().unwrap().id = "us.anthropic.claude-haiku-5".into();
        req.model_spec.as_mut().unwrap().name = "Claude Haiku 5".into();
        req.model = "us.anthropic.claude-haiku-5".into();
        req.thinking_level = ThinkingLevel::XHigh;
        let body = request_body_with_context(&req, Some("us-east-1"), None, false).unwrap();
        assert_eq!(
            body["additionalModelRequestFields"]["thinking"]["block_binding"]["prefix_mismatch_behavior"],
            "drop_block"
        );
        assert_eq!(
            body["additionalModelRequestFields"]["anthropic_beta"][0],
            THINKING_BINDING_CONTROLS_BETA
        );
        assert_eq!(
            body["additionalModelRequestFields"]["output_config"]["effort"],
            "xhigh"
        );
        assert_eq!(body["system"][1]["cachePoint"]["type"], "default");

        // GovCloud omits display and block_binding
        let gov = request_body_with_context(&req, Some("us-gov-west-1"), None, false).unwrap();
        assert!(
            gov["additionalModelRequestFields"]["thinking"]
                .get("display")
                .is_none()
        );
        assert!(
            gov["additionalModelRequestFields"]["thinking"]
                .get("block_binding")
                .is_none()
        );
        assert!(
            gov["additionalModelRequestFields"]
                .get("anthropic_beta")
                .is_none()
        );

        // Non-Claude GPT-5 uses reasoning.effort; gpt-oss uses flat reasoning_effort; Kimi uses thinkingLevelMap including "off"
        let mut gpt = request();
        gpt.model_spec.as_mut().unwrap().id = "openai.gpt-5.6".into();
        gpt.model_spec.as_mut().unwrap().name = "GPT-5.6".into();
        gpt.model = "openai.gpt-5.6".into();
        gpt.thinking_level = ThinkingLevel::XHigh;
        let gpt_body = request_body_with_context(&gpt, None, None, false).unwrap();
        assert_eq!(
            gpt_body["additionalModelRequestFields"]["reasoning"]["effort"],
            "xhigh"
        );

        let mut kimi = request();
        kimi.model_spec.as_mut().unwrap().id = "moonshot.kimi-k3".into();
        kimi.model_spec.as_mut().unwrap().name = "Kimi K3".into();
        kimi.model = "moonshot.kimi-k3".into();
        kimi.model_spec
            .as_mut()
            .unwrap()
            .thinking_level_map
            .insert("off".into(), Some("none".into()));
        kimi.model_spec.as_mut().unwrap().compat =
            Some(raw(&json!({"supportsReasoningReplay": false})));
        kimi.thinking_level = ThinkingLevel::Off;
        let kimi_body = request_body_with_context(&kimi, None, None, true).unwrap();
        assert_eq!(
            kimi_body["additionalModelRequestFields"]["reasoning_effort"],
            "none"
        );
        // force_cache adds cachePoint even for non-Claude ARN
        assert_eq!(kimi_body["system"][1]["cachePoint"]["type"], "default");

        // cacheDetails parses 1h cache writes
        let parsed = parse_usage(&json!({
            "usage": {
                "inputTokens": 10,
                "outputTokens": 5,
                "cacheWriteInputTokens": 40,
                "cacheDetails": [
                    {"ttl": "5m", "inputTokens": 15},
                    {"ttl": "1h", "inputTokens": 25}
                ]
            }
        }));
        assert_eq!(parsed.cache_write_1h, Some(25));

        // Retryable exception prefixes
        assert_eq!(
            payload_error("ServiceUnavailableException", &json!({"message": "busy"})),
            "Service unavailable: busy"
        );
    }
}
