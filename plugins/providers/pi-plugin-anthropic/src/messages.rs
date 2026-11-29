#![forbid(unsafe_code)]

//! Reusable Anthropic Messages wire projection and SSE stream adaptation.

use std::collections::{HashMap, HashSet};

use async_stream::stream;
use futures::StreamExt;
use pi_core::{
    AbortSignal, ContentBlock, ContentMetadata, Message, ProviderId, ResponseMetadata,
    ResponseMetadataPatch, StopReason, StreamEvent, ToolCallId, Usage,
};
use pi_plugin::{CacheRetention, ProviderError, ProviderRequest, ProviderStream};
use pi_provider::{HttpBodyStream, SseDecoder, TransportError};
use pi_utils::time::unix_timestamp_ms as now_ms;
use serde::Deserialize;
use serde_json::{Value, json};

#[allow(dead_code)] // Private Stage 2 adapter; production wiring is deferred to Task 11.
mod raw_payload_adapter {
    use std::time::Duration;

    use pi_core::json::{JsonBudget, JsonDocument, JsonError, JsonPolicy, JsonWriter};

    const MIB: u64 = 1024 * 1024;
    static ITEM: JsonPolicy = JsonPolicy::new(
        "provider.raw.anthropic.item",
        128 * MIB,
        0,
        Duration::from_secs(30),
    );
    static PAYLOAD: JsonPolicy = JsonPolicy::new(
        "provider.raw.anthropic.payload",
        0,
        512 * MIB,
        Duration::from_secs(30),
    );

    pub(super) struct RawItem(JsonDocument);

    impl RawItem {
        pub(super) fn admit(bytes: Vec<u8>) -> Result<Self, JsonError> {
            let mut budget = JsonBudget::start(&ITEM, None)?;
            Ok(Self(JsonDocument::parse_owned(bytes, &mut budget)?))
        }
    }

    pub(super) fn build_request(
        model: &str,
        messages: &RawItem,
        tools: &RawItem,
        thinking: &RawItem,
        sampling: &RawItem,
        extensions: &RawItem,
    ) -> Result<JsonDocument, JsonError> {
        let budget = JsonBudget::start(&PAYLOAD, None)?;
        let mut writer = JsonWriter::new(budget);
        writer.begin_object()?;
        writer.member_name("model")?;
        writer.string(model)?;
        writer.member_name("messages")?;
        writer.raw_value(messages.0.root())?;
        writer.member_name("tools")?;
        writer.raw_value(tools.0.root())?;
        writer.member_name("thinking")?;
        writer.raw_value(thinking.0.root())?;
        writer.member_name("sampling")?;
        writer.raw_value(sampling.0.root())?;
        writer.member_name("extensions")?;
        writer.raw_value(extensions.0.root())?;
        writer.end_object()?;
        writer.finish()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AnthropicMode {
    #[default]
    Standard,
    ClaudeCode,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AnthropicMessagesCompat {
    pub supports_eager_tool_input_streaming: Option<bool>,
    pub supports_long_cache_retention: Option<bool>,
    pub send_session_affinity_headers: Option<bool>,
    pub supports_cache_control_on_tools: Option<bool>,
    pub supports_temperature: Option<bool>,
    pub force_adaptive_thinking: Option<bool>,
    pub allow_empty_signature: Option<bool>,
    pub supports_strict_tools: Option<bool>,
    pub allowed_fallback_models: Option<Vec<AnthropicFallbackModel>>,
    pub supports_tool_references: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum AnthropicFallbackModel {
    Legacy(String),
    Model {
        provider: String,
        model: String,
        cost: pi_core::ModelCost,
    },
}
impl AnthropicFallbackModel {
    fn model(&self) -> &str {
        match self {
            Self::Legacy(model) | Self::Model { model, .. } => model,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedAnthropicMessagesCompat {
    pub supports_strict_tools: bool,
    pub supports_eager_tool_input_streaming: bool,
    pub supports_long_cache_retention: bool,
    pub send_session_affinity_headers: bool,
    pub supports_cache_control_on_tools: bool,
    pub supports_temperature: bool,
    pub force_adaptive_thinking: bool,
    pub allow_empty_signature: bool,
    pub supports_tool_references: bool,
    pub allowed_fallback_models: Vec<AnthropicFallbackModel>,
}

pub(crate) fn compatibility(request: &ProviderRequest) -> ResolvedAnthropicMessagesCompat {
    let configured = request
        .model_spec
        .as_ref()
        .and_then(|model| model.compat.clone())
        .and_then(|value| serde_json::from_value::<AnthropicMessagesCompat>(value).ok())
        .unwrap_or_default();
    let default_tool_references = request.model_spec.as_ref().is_some_and(|model| {
        if model.provider.as_str() != "anthropic" || model.id.as_str().contains("haiku") {
            return false;
        }
        let id = model.id.as_str();
        id.contains("-4-5") || id.contains("-4-6") || id.contains("-4-7") || id.contains("-5-")
    });
    ResolvedAnthropicMessagesCompat {
        supports_strict_tools: configured.supports_strict_tools.unwrap_or(false),
        supports_eager_tool_input_streaming: configured
            .supports_eager_tool_input_streaming
            .unwrap_or(true),
        supports_long_cache_retention: configured.supports_long_cache_retention.unwrap_or(true),
        send_session_affinity_headers: configured.send_session_affinity_headers.unwrap_or(false),
        supports_cache_control_on_tools: configured.supports_cache_control_on_tools.unwrap_or(true),
        supports_temperature: configured.supports_temperature.unwrap_or(true),
        force_adaptive_thinking: configured.force_adaptive_thinking.unwrap_or(false),
        allow_empty_signature: configured.allow_empty_signature.unwrap_or(false),
        supports_tool_references: configured
            .supports_tool_references
            .unwrap_or(default_tool_references),
        allowed_fallback_models: configured.allowed_fallback_models.unwrap_or_default(),
    }
}

/// Projects a semantic request into the Anthropic Messages payload.
pub fn request_body(
    request: &ProviderRequest,
    mode: AnthropicMode,
) -> Result<Value, ProviderError> {
    let compat = compatibility(request);
    let deferred_names = if compat.supports_tool_references {
        request
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::ToolResult(message) => message.added_tool_names.as_ref(),
                _ => None,
            })
            .flatten()
            .cloned()
            .collect::<HashSet<_>>()
    } else {
        HashSet::new()
    };
    let mut loaded_tools = HashSet::new();
    let mut messages = request
        .messages
        .iter()
        .flat_map(|message| {
            project_message(message, mode, &compat, &deferred_names, &mut loaded_tools)
        })
        .collect::<Vec<_>>();
    let mut tools = request
        .tools
        .iter()
        .filter(|tool| !deferred_names.contains(&tool.name))
        .map(|tool| tool_value(tool, mode, &compat, false))
        .collect::<Result<Vec<_>, _>>()?;
    tools.extend(
        request
            .tools
            .iter()
            .filter(|tool| deferred_names.contains(&tool.name))
            .map(|tool| tool_value(tool, mode, &compat, true))
            .collect::<Result<Vec<_>, _>>()?,
    );
    let mut system = Vec::new();
    if mode == AnthropicMode::ClaudeCode {
        system.push(json!({
            "type": "text",
            "text": "You are Claude Code, Anthropic's official CLI for Claude."
        }));
    }
    let system_prompt = pi_core::SystemMessage::fold(&request.system_prompt, &request.messages);
    if !system_prompt.is_empty() {
        system.push(json!({"type": "text", "text": system_prompt}));
    }
    let mut body = json!({
        "model": request.model.as_str(),
        "messages": messages,
        "max_tokens": request.max_output_tokens.unwrap_or(16_384),
        "stream": true
    });
    if !compat.allowed_fallback_models.is_empty() {
        body["fallbacks"] = json!(
            compat
                .allowed_fallback_models
                .iter()
                .map(|fallback| json!({"model":fallback.model()}))
                .collect::<Vec<_>>()
        );
    }
    if !system.is_empty() {
        body["system"] = Value::Array(system.clone());
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools.clone());
    }
    let reasoning_model = request.model_spec.as_ref().map_or(
        request.thinking_level != pi_core::ThinkingLevel::Off,
        |model| model.reasoning,
    );
    if reasoning_model && request.thinking_level != pi_core::ThinkingLevel::Off {
        if compat.force_adaptive_thinking {
            body["thinking"] = json!({"type": "adaptive", "display": "summarized"});
            let effort = request
                .model_spec
                .as_ref()
                .and_then(|model| {
                    model
                        .thinking_level_map
                        .get(request.thinking_level.as_str())
                })
                .map_or_else(
                    || Some(request.thinking_level.as_str().to_string()),
                    Clone::clone,
                );
            if let Some(effort) = effort {
                body["output_config"] = json!({"effort": effort});
            }
        } else {
            let max_tokens = request.max_output_tokens.unwrap_or(16_384);
            let budget = request
                .thinking_budgets
                .and_then(|budgets| budgets.for_level(request.thinking_level))
                .unwrap_or_else(|| thinking_budget(request.thinking_level))
                .min(max_tokens.saturating_sub(1_024));
            // Pi uses thinkingBudgetTokens || 1024 at the wire boundary. Keep
            // that zero fallback even when a tiny fitted ceiling leaves no room.
            let budget = if budget == 0 { 1_024 } else { budget };
            body["thinking"] = json!({
                "type": "enabled",
                "budget_tokens": budget,
                "display": "summarized"
            });
        }
    } else if reasoning_model
        && request
            .model_spec
            .as_ref()
            .is_none_or(|model| model.thinking_level_map.get("off") != Some(&None))
    {
        body["thinking"] = json!({"type": "disabled"});
    }
    if compat.supports_temperature
        && request.thinking_level == pi_core::ThinkingLevel::Off
        && let Some(temperature) = request.sampling_params.get("temperature")
    {
        body["temperature"] = temperature.clone();
    }
    if cache_retention(request) != CacheRetention::None {
        let cache_control = if cache_retention(request) == CacheRetention::Long
            && compat.supports_long_cache_retention
        {
            json!({"type": "ephemeral", "ttl": "1h"})
        } else {
            json!({"type": "ephemeral"})
        };
        apply_cache_control(
            &mut system,
            &mut messages,
            &mut tools,
            &cache_control,
            compat.supports_cache_control_on_tools,
        );
        if !system.is_empty() {
            body["system"] = Value::Array(system);
        }
        body["messages"] = Value::Array(messages);
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools);
        }
    }
    Ok(body)
}

fn tool_value(
    tool: &pi_core::ToolSpec,
    mode: AnthropicMode,
    compat: &ResolvedAnthropicMessagesCompat,
    deferred: bool,
) -> Result<Value, ProviderError> {
    let strict = pi_provider::resolve_json_schema_sampling_with(
        tool,
        compat.supports_strict_tools,
        anthropic_unsupported,
    )
    .map_err(ProviderError::Protocol)?;
    let schema = strict.as_ref().unwrap_or(&tool.parameters);
    let mut input = json!({"type":"object","properties":schema.get("properties").cloned().unwrap_or_else(||json!({})),"required":schema.get("required").cloned().unwrap_or_else(||json!([]))});
    for key in ["additionalProperties", "$defs", "definitions"] {
        if let Some(value) = schema.get(key) {
            input[key] = value.clone();
        }
    }
    if let Some(mut transformed) = strict.clone() {
        transformed
            .as_object_mut()
            .expect("strict object")
            .extend(input.as_object().expect("object").clone());
        input = transformed;
    }
    let mut value = json!({"name":outbound_tool_name(&tool.name,mode),"description":tool.description,"input_schema":input});
    if strict.is_some() {
        value["strict"] = json!(true);
    }
    if deferred {
        value["defer_loading"] = json!(true);
    }
    if compat.supports_eager_tool_input_streaming {
        value["eager_input_streaming"] = json!(true);
    }
    Ok(value)
}
fn anthropic_unsupported(key: &str, value: &Value) -> bool {
    match key {
        "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf"
        | "maxItems" | "uniqueItems" | "minContains" | "maxContains" | "minProperties"
        | "maxProperties" => true,
        "minItems" => value != &json!(0) && value != &json!(1),
        "format" => !value.as_str().is_some_and(|format| {
            [
                "date-time",
                "time",
                "date",
                "duration",
                "email",
                "hostname",
                "uri",
                "ipv4",
                "ipv6",
                "uuid",
            ]
            .contains(&format)
        }),
        _ => false,
    }
}

fn thinking_budget(level: pi_core::ThinkingLevel) -> u64 {
    match level {
        pi_core::ThinkingLevel::Minimal => 1_024,
        pi_core::ThinkingLevel::Low => 2_048,
        pi_core::ThinkingLevel::Medium => 8_192,
        pi_core::ThinkingLevel::High
        | pi_core::ThinkingLevel::XHigh
        | pi_core::ThinkingLevel::Max => 16_384,
        pi_core::ThinkingLevel::Off => 0,
    }
}

fn cache_retention(request: &ProviderRequest) -> CacheRetention {
    request.cache_retention.unwrap_or_else(|| {
        match std::env::var("PI_CACHE_RETENTION").as_deref() {
            Ok("none") => CacheRetention::None,
            Ok("long") => CacheRetention::Long,
            _ => CacheRetention::Short,
        }
    })
}

fn apply_cache_control(
    system: &mut [Value],
    messages: &mut [Value],
    tools: &mut [Value],
    cache_control: &Value,
    supports_cache_control_on_tools: bool,
) {
    for block in system {
        block["cache_control"] = cache_control.clone();
    }
    if supports_cache_control_on_tools && let Some(tool) = tools.last_mut() {
        tool["cache_control"] = cache_control.clone();
    }
    let Some(content) = messages
        .iter_mut()
        .rev()
        .find_map(|message| message.get_mut("content").and_then(Value::as_array_mut))
    else {
        return;
    };
    if let Some(block) = content.iter_mut().rev().find(|block| {
        matches!(
            block.get("type").and_then(Value::as_str),
            Some("text" | "tool_result")
        )
    }) {
        block["cache_control"] = cache_control.clone();
    }
}

/// Adapts an accepted Anthropic Messages SSE body into a semantic provider stream.
pub fn stream(
    provider: ProviderId,
    model: pi_core::ModelId,
    api: impl Into<String>,
    mut body: HttpBodyStream,
    signal: AbortSignal,
    mode: AnthropicMode,
) -> ProviderStream {
    let api = api.into();
    Box::pin(stream! {
        yield Ok(StreamEvent::Start {
            metadata: ResponseMetadata::new(provider, model.clone(), api, now_ms()),
        });
        let mut decoder = SseDecoder::new();
        let mut state = StreamState::new(mode, &model);
        loop {
            let next = tokio::select! {
                _ = signal.wait() => { yield Err(ProviderError::Aborted); return; }
                next = body.next() => next,
            };
            match next {
                Some(Ok(bytes)) => {
                    let events = match decoder.push(&bytes) {
                        Ok(events) => events,
                        Err(error) => { yield Err(map_transport_error(error)); return; }
                    };
                    for event in events {
                        match state.consume(&event.data) {
                            Ok(events) => {
                                let done = events.iter().any(|event| matches!(event, StreamEvent::Done { .. }));
                                for event in events { yield Ok(event); }
                                if done { return; }
                            }
                            Err(error) => { yield Err(error); return; }
                        }
                    }
                }
                Some(Err(error)) => { yield Err(map_transport_error(error)); return; }
                None => {
                    match decoder.finish() {
                        Ok(Some(event)) => match state.consume(&event.data) {
                            Ok(events) => for event in events { yield Ok(event); },
                            Err(error) => { yield Err(error); return; }
                        },
                        Ok(None) => {}
                        Err(error) => { yield Err(map_transport_error(error)); return; }
                    }
                    for event in state.finish() { yield Ok(event); }
                    return;
                }
            }
        }
    })
}

fn project_message(
    message: &Message,
    mode: AnthropicMode,
    compat: &ResolvedAnthropicMessagesCompat,
    deferred_names: &HashSet<String>,
    loaded_tools: &mut HashSet<String>,
) -> Vec<Value> {
    match message {
        Message::System(_) => Vec::new(),
        Message::User(message) => vec![json!({
            "role": "user",
            "content": message.content.iter().filter_map(project_user_block).collect::<Vec<_>>()
        })],
        Message::Custom(message) => vec![json!({
            "role": "user",
            "content": message
                .content
                .to_blocks()
                .iter()
                .filter_map(project_user_block)
                .collect::<Vec<_>>()
        })],
        Message::Assistant(message) => vec![json!({
            "role": "assistant",
            "content": message.content.iter().filter_map(|block| {
                project_assistant_block(block, mode, compat.allow_empty_signature)
            }).collect::<Vec<_>>()
        })],
        Message::ToolResult(message) => {
            let references = message
                .added_tool_names
                .iter()
                .flatten()
                .filter(|name| deferred_names.contains(*name))
                .filter(|name| loaded_tools.insert((*name).clone()))
                .map(|name| {
                    json!({
                        "type": "tool_reference",
                        "tool_name": outbound_tool_name(name, mode)
                    })
                })
                .collect::<Vec<_>>();
            let text = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.text.as_str()),
                    ContentBlock::Thinking(text) => Some(text.thinking.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let has_references = !references.is_empty();
            let content = if !has_references {
                Value::String(text.clone())
            } else {
                Value::Array(references)
            };
            let mut projected = vec![json!({
                "role": "user",
                "content": [{
                "type": "tool_result",
                "tool_use_id": message.tool_call_id.as_str(),
                "content": content,
                "is_error": message.is_error
            }]
            })];
            if !text.is_empty() && has_references {
                projected.push(json!({
                    "role": "user",
                    "content": [{"type": "text", "text": text}]
                }));
            }
            projected
        }
    }
}

fn project_user_block(block: &ContentBlock) -> Option<Value> {
    match block {
        ContentBlock::Text(text) => Some(json!({"type": "text", "text": text.text})),
        ContentBlock::Image(image) => Some(json!({
            "type": "image",
            "source": {"type": "base64", "media_type": image.mime_type, "data": image.data}
        })),
        _ => None,
    }
}

fn project_assistant_block(
    block: &ContentBlock,
    mode: AnthropicMode,
    allow_empty_signature: bool,
) -> Option<Value> {
    match block {
        ContentBlock::Text(text) => Some(json!({"type": "text", "text": text.text})),
        ContentBlock::Thinking(thinking) if thinking.redacted == Some(true) => Some(json!({
            "type": "redacted_thinking",
            "data": thinking.thinking_signature.clone().unwrap_or_default()
        })),
        ContentBlock::Thinking(thinking) => {
            let signature = thinking.thinking_signature.as_deref().unwrap_or_default();
            if signature.trim().is_empty() && !allow_empty_signature {
                (!thinking.thinking.trim().is_empty())
                    .then(|| json!({"type": "text", "text": thinking.thinking}))
            } else {
                Some(json!({
                    "type": "thinking", "thinking": thinking.thinking,
                    "signature": signature
                }))
            }
        }
        ContentBlock::ToolCall(call) => Some(json!({
            "type": "tool_use", "id": call.id.as_str(),
            "name": outbound_tool_name(&call.name, mode), "input": call.arguments
        })),
        ContentBlock::Image(_) => None,
    }
}

#[derive(Default)]
struct BlockState {
    content_index: usize,
    kind: BlockKind,
    signature: String,
}

#[derive(Default, PartialEq, Eq)]
enum BlockKind {
    Text,
    Thinking,
    Tool,
    #[default]
    Unknown,
}

struct StreamState {
    blocks: HashMap<u64, BlockState>,
    next_index: usize,
    usage: Usage,
    reason: Option<StopReason>,
    closed: bool,
    mode: AnthropicMode,
    requested_model: String,
}

impl StreamState {
    fn new(mode: AnthropicMode, model: &pi_core::ModelId) -> Self {
        Self {
            blocks: HashMap::new(),
            next_index: 0,
            usage: Usage::default(),
            reason: None,
            closed: false,
            mode,
            requested_model: model.as_str().to_string(),
        }
    }

    fn consume(&mut self, data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
        let value: Value = serde_json::from_str(data).map_err(|error| {
            ProviderError::Protocol(format!("invalid Anthropic SSE JSON: {error}"))
        })?;
        let mut events = Vec::new();
        match value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "message_start" => {
                self.update_usage(value.pointer("/message/usage"));
                let patch = ResponseMetadataPatch {
                    response_model: value
                        .pointer("/message/model")
                        .and_then(Value::as_str)
                        .filter(|model| *model != self.requested_model.as_str())
                        .map(str::to_string),
                    response_id: value
                        .pointer("/message/id")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    ..ResponseMetadataPatch::default()
                };
                if patch.response_model.is_some() || patch.response_id.is_some() {
                    events.push(StreamEvent::Metadata { patch });
                }
            }
            "content_block_start" => {
                let wire_index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                let block = value.get("content_block").unwrap_or(&Value::Null);
                let kind = block
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let index = self.next_index;
                self.next_index += 1;
                let kind = match kind {
                    "text" => {
                        events.push(StreamEvent::TextStart {
                            content_index: index,
                        });
                        BlockKind::Text
                    }
                    "thinking" | "redacted_thinking" => {
                        events.push(StreamEvent::ThinkingStart {
                            content_index: index,
                        });
                        if kind == "redacted_thinking" {
                            events.push(StreamEvent::ContentMetadata {
                                content_index: index,
                                metadata: ContentMetadata::Thinking {
                                    redacted: Some(true),
                                },
                            });
                            events.push(StreamEvent::ThinkingDelta {
                                content_index: index,
                                delta: "[Reasoning redacted]".to_string(),
                            });
                        }
                        BlockKind::Thinking
                    }
                    "tool_use" => {
                        events.push(StreamEvent::ToolCallStart {
                            content_index: index,
                            id: ToolCallId::new(
                                block.get("id").and_then(Value::as_str).unwrap_or_default(),
                            ),
                            name: inbound_tool_name(
                                block
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default(),
                                self.mode,
                            ),
                        });
                        BlockKind::Tool
                    }
                    _ => BlockKind::Unknown,
                };
                if kind != BlockKind::Unknown {
                    let signature =
                        if block.get("type").and_then(Value::as_str) == Some("redacted_thinking") {
                            block
                                .get("data")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string()
                        } else {
                            block
                                .get("signature")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string()
                        };
                    self.blocks.insert(
                        wire_index,
                        BlockState {
                            content_index: index,
                            kind,
                            signature,
                        },
                    );
                }
            }
            "content_block_delta" => {
                let wire_index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(block) = self.blocks.get_mut(&wire_index) {
                    let delta = value.get("delta").unwrap_or(&Value::Null);
                    match block.kind {
                        BlockKind::Text => {
                            if let Some(text) = delta.get("text").and_then(Value::as_str) {
                                events.push(StreamEvent::TextDelta {
                                    content_index: block.content_index,
                                    delta: text.to_string(),
                                });
                            }
                        }
                        BlockKind::Thinking => {
                            if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                                events.push(StreamEvent::ThinkingDelta {
                                    content_index: block.content_index,
                                    delta: text.to_string(),
                                });
                            }
                            if let Some(signature) = delta.get("signature").and_then(Value::as_str)
                            {
                                block.signature.push_str(signature);
                            }
                        }
                        BlockKind::Tool => {
                            if let Some(json) = delta.get("partial_json").and_then(Value::as_str) {
                                events.push(StreamEvent::ToolCallDelta {
                                    content_index: block.content_index,
                                    arguments_delta: json.to_string(),
                                });
                            }
                        }
                        BlockKind::Unknown => {}
                    }
                }
            }
            "content_block_stop" => {
                let wire_index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(block) = self.blocks.remove(&wire_index) {
                    match block.kind {
                        BlockKind::Text => events.push(StreamEvent::TextEnd {
                            content_index: block.content_index,
                            text_signature: None,
                        }),
                        BlockKind::Thinking => events.push(StreamEvent::ThinkingEnd {
                            content_index: block.content_index,
                            thinking_signature: (!block.signature.is_empty())
                                .then_some(block.signature),
                        }),
                        BlockKind::Tool => events.push(StreamEvent::ToolCallEnd {
                            content_index: block.content_index,
                            thought_signature: None,
                        }),
                        BlockKind::Unknown => {}
                    }
                }
            }
            "message_delta" => {
                self.update_usage(value.get("usage"));
                if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.reason = Some(map_stop_reason(reason));
                    events.push(StreamEvent::Metadata {
                        patch: ResponseMetadataPatch {
                            raw_stop_reason: Some(reason.to_string()),
                            ..ResponseMetadataPatch::default()
                        },
                    });
                }
            }
            "message_stop" => {
                self.closed = true;
                events.push(StreamEvent::Done {
                    reason: self.reason.unwrap_or(StopReason::Stop),
                    usage: self.usage.clone(),
                });
            }
            "error" => {
                let message = value
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic request failed");
                return Err(ProviderError::Failure(message.to_string()));
            }
            _ => {}
        }
        Ok(events)
    }

    fn update_usage(&mut self, usage: Option<&Value>) {
        let Some(usage) = usage else {
            return;
        };
        if let Some(value) = usage.get("input_tokens").and_then(Value::as_u64) {
            self.usage.input = value;
        }
        if let Some(value) = usage.get("output_tokens").and_then(Value::as_u64) {
            self.usage.output = value;
        }
        if let Some(value) = usage.get("cache_read_input_tokens").and_then(Value::as_u64) {
            self.usage.cache_read = value;
        }
        if let Some(value) = usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
        {
            self.usage.cache_write = value;
        }
        if let Some(value) = usage
            .pointer("/cache_creation/ephemeral_1h_input_tokens")
            .and_then(Value::as_u64)
        {
            self.usage.cache_write_1h = Some(value);
        }
        self.usage.reasoning = usage
            .pointer("/output_tokens_details/thinking_tokens")
            .and_then(Value::as_u64);
        self.usage.total_tokens =
            self.usage.input + self.usage.output + self.usage.cache_read + self.usage.cache_write;
    }

    fn finish(&mut self) -> Vec<StreamEvent> {
        if self.closed {
            return Vec::new();
        }
        self.closed = true;
        vec![StreamEvent::Done {
            reason: self.reason.unwrap_or(StopReason::Stop),
            usage: self.usage.clone(),
        }]
    }
}

pub(crate) fn outbound_tool_name(name: &str, mode: AnthropicMode) -> String {
    if mode != AnthropicMode::ClaudeCode {
        return name.to_string();
    }
    match name.to_ascii_lowercase().as_str() {
        "read" => "Read",
        "write" => "Write",
        "edit" => "Edit",
        "bash" => "Bash",
        "grep" => "Grep",
        "find" | "glob" => "Glob",
        _ => name,
    }
    .to_string()
}

fn inbound_tool_name(name: &str, mode: AnthropicMode) -> String {
    if mode != AnthropicMode::ClaudeCode {
        return name.to_string();
    }
    match name.to_ascii_lowercase().as_str() {
        "read" => "read",
        "write" => "write",
        "edit" => "edit",
        "bash" => "bash",
        "grep" => "grep",
        "glob" => "find",
        _ => name,
    }
    .to_string()
}

fn map_stop_reason(reason: &str) -> StopReason {
    match reason {
        "tool_use" => StopReason::ToolUse,
        "max_tokens" | "model_context_window_exceeded" => StopReason::Length,
        _ => StopReason::Stop,
    }
}

fn map_transport_error(error: TransportError) -> ProviderError {
    error.into_provider_error()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_core::{ModelId, ThinkingLevel, ToolExecutionMode, ToolSpec, UserMessage};

    #[test]
    fn strict_schema_rejects_anthropic_keywords_and_preserves_non_strict_definitions() {
        let request = ProviderRequest {
            model: "claude".into(),
            model_spec: None,
            system_prompt: String::new(),
            messages: vec![],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            thinking_budgets: None,
            max_output_tokens: None,
            cache_retention: None,
            headers: Default::default(),
            sampling_params: Default::default(),
            session_id: None,
        };
        let mut compat = compatibility(&request);
        compat.supports_strict_tools = true;
        let mut tool = ToolSpec {
            name: "read".into(),
            label: String::new(),
            description: String::new(),
            parameters: json!({"type":"object","properties":{"line":{"type":"integer","minimum":1}}}),
            output_schema: None,
            constrained_sampling: Some(pi_core::ConstrainedSampling::JsonSchema {
                strict: pi_core::ToolSchemaStrict::Prefer,
            }),
            execution_mode: ToolExecutionMode::Parallel,
            prompt_snippet: None,
            prompt_guidelines: vec![],
        };
        let body = tool_value(&tool, AnthropicMode::Standard, &compat, false).unwrap();
        assert!(body.get("strict").is_none());
        tool.constrained_sampling = Some(pi_core::ConstrainedSampling::JsonSchema {
            strict: pi_core::ToolSchemaStrict::Require,
        });
        assert!(
            tool_value(&tool, AnthropicMode::Standard, &compat, false)
                .unwrap_err()
                .to_string()
                .contains("minimum")
        );
        tool.constrained_sampling = None;
        tool.parameters = json!({"type":"object","properties":{"value":{"$ref":"#/$defs/value"}},"$defs":{"value":{"type":"string"}},"additionalProperties":false,"anyOf":[]});
        let body = tool_value(&tool, AnthropicMode::Standard, &compat, false).unwrap();
        assert_eq!(body["input_schema"]["$defs"], tool.parameters["$defs"]);
        assert_eq!(body["input_schema"]["additionalProperties"], false);
        assert!(body["input_schema"].get("anyOf").is_none());
    }

    #[test]
    fn claude_code_mode_adds_identity_and_maps_tool_names() {
        let mut model = pi_core::ModelSpec::new(
            "anthropic",
            "claude-sonnet-4-6",
            "Claude Sonnet 4.6",
            "anthropic-messages",
        );
        model.reasoning = true;
        model.compat = Some(json!({"forceAdaptiveThinking": true}));
        let request = ProviderRequest {
            model: ModelId::new("claude-sonnet-4-6"),
            model_spec: Some(model),
            system_prompt: "system".to_string(),
            messages: vec![Message::User(UserMessage::text("hello", 0))],
            tools: vec![ToolSpec {
                output_schema: None,
                constrained_sampling: None,
                name: "read".to_string(),
                label: "Read".to_string(),
                description: "read".to_string(),
                parameters: json!({"type": "object"}),
                execution_mode: ToolExecutionMode::Parallel,
                prompt_snippet: None,
                prompt_guidelines: Vec::new(),
            }],
            thinking_level: ThinkingLevel::High,
            thinking_budgets: None,
            max_output_tokens: Some(100),
            cache_retention: None,
            headers: Default::default(),
            sampling_params: Default::default(),
            session_id: None,
        };
        let body = request_body(&request, AnthropicMode::ClaudeCode).unwrap();
        assert_eq!(
            body["system"][0]["text"],
            "You are Claude Code, Anthropic's official CLI for Claude."
        );
        assert_eq!(body["tools"][0]["name"], "Read");
        assert_eq!(body["output_config"]["effort"], "high");
    }

    #[test]
    fn request_cache_override_disables_all_anthropic_breakpoints() {
        let mut req = ProviderRequest {
            model: "claude".into(),
            model_spec: None,
            system_prompt: "summary".into(),
            messages: vec![Message::User(UserMessage::text("history", 1))],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            thinking_budgets: None,
            max_output_tokens: Some(100),
            cache_retention: Some(CacheRetention::None),
            headers: Default::default(),
            sampling_params: Default::default(),
            session_id: Some("summary-route".into()),
        };
        for mode in [AnthropicMode::Standard, AnthropicMode::ClaudeCode] {
            assert!(
                !request_body(&req, mode)
                    .unwrap()
                    .to_string()
                    .contains("cache_control")
            );
        }
        req.cache_retention = Some(CacheRetention::Long);
        assert_eq!(
            request_body(&req, AnthropicMode::Standard).unwrap()["system"][0]["cache_control"]["ttl"],
            "1h"
        );
    }

    #[test]
    fn thinking_budget_respects_fitted_output_ceiling_and_legacy_zero_fallback() {
        let mut req = ProviderRequest {
            model: "claude-3-7-sonnet".into(),
            model_spec: None,
            system_prompt: "summary".into(),
            messages: vec![Message::User(UserMessage::text("history", 1))],
            tools: vec![],
            thinking_level: ThinkingLevel::High,
            thinking_budgets: None,
            max_output_tokens: None,
            cache_retention: Some(CacheRetention::None),
            headers: Default::default(),
            sampling_params: Default::default(),
            session_id: None,
        };
        // Anthropic's wire builder uses thinkingBudgetTokens || 1024, not max(1).
        for (ceiling, expected) in [(20_000, 16_384), (4_096, 3_072), (1_024, 1_024), (1, 1_024)] {
            req.max_output_tokens = Some(ceiling);
            let body = request_body(&req, AnthropicMode::Standard).unwrap();
            assert_eq!(body["max_tokens"], ceiling);
            assert_eq!(body["thinking"]["budget_tokens"], expected);
        }
        req.max_output_tokens = Some(8_000);
        req.thinking_budgets = Some(pi_core::ThinkingBudgets {
            high: Some(0),
            ..Default::default()
        });
        assert_eq!(
            request_body(&req, AnthropicMode::Standard).unwrap()["thinking"]["budget_tokens"],
            1_024
        );
    }

    #[test]
    fn stream_state_preserves_response_metadata_and_redacted_thinking() {
        let mut state = StreamState::new(AnthropicMode::Standard, &ModelId::new("requested-model"));
        let start = state
            .consume(
                r#"{"type":"message_start","message":{"id":"msg-1","model":"resolved-model","usage":{}}}"#,
            )
            .unwrap();
        assert!(matches!(
            &start[0],
            StreamEvent::Metadata { patch }
                if patch.response_id.as_deref() == Some("msg-1")
                    && patch.response_model.as_deref() == Some("resolved-model")
        ));

        let redacted = state
            .consume(
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"opaque"}}"#,
            )
            .unwrap();
        assert!(redacted.iter().any(|event| matches!(
            event,
            StreamEvent::ContentMetadata {
                metadata: ContentMetadata::Thinking {
                    redacted: Some(true)
                },
                ..
            }
        )));
        assert!(redacted.iter().any(|event| matches!(
            event,
            StreamEvent::ThinkingDelta { delta, .. } if delta == "[Reasoning redacted]"
        )));

        let delta = state
            .consume(r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{}}"#)
            .unwrap();
        assert!(matches!(
            &delta[0],
            StreamEvent::Metadata { patch }
                if patch.raw_stop_reason.as_deref() == Some("max_tokens")
        ));
    }
}
