#![forbid(unsafe_code)]

//! Reusable Anthropic Messages wire projection and SSE stream adaptation.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_stream::stream;
use futures::StreamExt;
use pi_core::{
    AbortSignal, ContentBlock, ContentMetadata, Environment, ImageContent, Message, ModelSpec,
    ProviderId, ResponseMetadata, ResponseMetadataPatch, StopReason, StreamEvent, SystemMessage,
    ToolCallId, ToolDeclaration, ToolSpec, Usage,
};
use pi_plugin::{CacheRetention, ProviderError, ProviderRequest, ProviderStream};
use pi_provider::{
    HttpBodyStream, SseDecoder, TransformTarget, TransportError, adjust_max_tokens_for_thinking,
    apply_openrouter_reported_cost, clamp_max_tokens_to_context, is_openrouter_endpoint,
    resolve_cache_retention, split_error_tool_result_images, transform_messages,
};
use pi_utils::time::unix_timestamp_ms as now_ms;
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) mod raw_payload_adapter {
    use std::sync::Arc;

    use pi_core::json::parse_raw_value;
    use pi_plugin::ProviderError;
    use serde_json::value::RawValue;

    pub(crate) fn build_request(encoded: Vec<u8>) -> Result<Arc<RawValue>, ProviderError> {
        parse_raw_value(&encoded).map_err(|error| ProviderError::Protocol(error.to_string()))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AnthropicMode {
    #[default]
    Standard,
    ClaudeCode,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AnthropicSessionAffinityFormat {
    #[default]
    Anthropic,
    Openrouter,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AnthropicMessagesCompat {
    pub supports_eager_tool_input_streaming: Option<bool>,
    pub supports_long_cache_retention: Option<bool>,
    pub send_session_affinity_headers: Option<bool>,
    pub session_affinity_format: Option<AnthropicSessionAffinityFormat>,
    pub send_session_metadata_user_id: Option<bool>,
    pub supports_cache_control_on_tools: Option<bool>,
    pub supports_temperature: Option<bool>,
    pub force_adaptive_thinking: Option<bool>,
    pub allow_empty_signature: Option<bool>,
    pub supports_strict_tools: Option<bool>,
    pub allowed_fallback_models: Option<Vec<AnthropicFallbackModel>>,
    pub supports_tool_references: Option<bool>,
    pub supports_mid_convo_system_messages: Option<bool>,
    pub supports_mid_convo_tool_changes: Option<bool>,
    pub supports_mid_convo_effort: Option<bool>,
    pub supports_message_threads: Option<bool>,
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
    pub(crate) fn model(&self) -> &str {
        match self {
            Self::Legacy(model) | Self::Model { model, .. } => model,
        }
    }

    pub(crate) fn cost_for(
        &self,
        provider: &str,
        response_model: &str,
    ) -> Option<&pi_core::ModelCost> {
        match self {
            Self::Model {
                provider: fallback_provider,
                model,
                cost,
            } if fallback_provider == provider && model == response_model => Some(cost),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedAnthropicMessagesCompat {
    pub supports_strict_tools: bool,
    pub supports_eager_tool_input_streaming: bool,
    pub supports_long_cache_retention: bool,
    pub send_session_affinity_headers: bool,
    pub session_affinity_format: AnthropicSessionAffinityFormat,
    pub send_session_metadata_user_id: bool,
    pub supports_cache_control_on_tools: bool,
    pub supports_temperature: bool,
    pub force_adaptive_thinking: bool,
    pub allow_empty_signature: bool,
    pub supports_tool_references: bool,
    pub allowed_fallback_models: Vec<AnthropicFallbackModel>,
    pub supports_mid_convo_system_messages: bool,
    pub supports_mid_convo_tool_changes: bool,
    pub supports_mid_convo_effort: bool,
    pub supports_message_threads: bool,
}

#[cfg(test)]
pub(crate) fn compatibility(request: &ProviderRequest) -> ResolvedAnthropicMessagesCompat {
    compatibility_with_base_url(request, None)
}

pub(crate) fn compatibility_with_base_url(
    request: &ProviderRequest,
    fallback_base_url: Option<&str>,
) -> ResolvedAnthropicMessagesCompat {
    let configured = request
        .model_spec
        .as_ref()
        .and_then(|model| model.compat.clone())
        .and_then(|value| serde_json::from_str::<AnthropicMessagesCompat>(value.get()).ok())
        .unwrap_or_default();
    let provider = request
        .model_spec
        .as_ref()
        .map_or("", |model| model.provider.as_str());
    let base_url = request
        .model_spec
        .as_ref()
        .and_then(|model| model.base_url.as_deref())
        .or(fallback_base_url);
    let openrouter = is_openrouter_endpoint(provider, base_url);
    let default_tool_references = request.model_spec.as_ref().is_some_and(|model| {
        if model.provider.as_str() != "anthropic" || model.id.as_str().contains("haiku") {
            return false;
        }
        let id = model.id.as_str();
        id.contains("-4-5") || id.contains("-4-6") || id.contains("-4-7") || id.contains("-5-")
    });
    let default_threads = base_url.is_some_and(|url| url.contains("api.anthropic.com"));
    ResolvedAnthropicMessagesCompat {
        supports_strict_tools: configured.supports_strict_tools.unwrap_or(false),
        supports_eager_tool_input_streaming: configured
            .supports_eager_tool_input_streaming
            .unwrap_or(true),
        supports_long_cache_retention: configured.supports_long_cache_retention.unwrap_or(true),
        send_session_affinity_headers: configured
            .send_session_affinity_headers
            .unwrap_or(openrouter),
        session_affinity_format: configured.session_affinity_format.unwrap_or(if openrouter {
            AnthropicSessionAffinityFormat::Openrouter
        } else {
            AnthropicSessionAffinityFormat::Anthropic
        }),
        send_session_metadata_user_id: configured.send_session_metadata_user_id.unwrap_or(false),
        supports_cache_control_on_tools: configured.supports_cache_control_on_tools.unwrap_or(true),
        supports_temperature: configured.supports_temperature.unwrap_or(true),
        force_adaptive_thinking: configured.force_adaptive_thinking.unwrap_or(false),
        allow_empty_signature: configured.allow_empty_signature.unwrap_or(false),
        supports_tool_references: configured
            .supports_tool_references
            .unwrap_or(default_tool_references),
        allowed_fallback_models: configured.allowed_fallback_models.unwrap_or_default(),
        supports_mid_convo_system_messages: configured
            .supports_mid_convo_system_messages
            .unwrap_or(false),
        supports_mid_convo_tool_changes: configured
            .supports_mid_convo_tool_changes
            .unwrap_or(false),
        supports_mid_convo_effort: configured.supports_mid_convo_effort.unwrap_or(false),
        supports_message_threads: configured
            .supports_message_threads
            .unwrap_or(default_threads),
    }
}

pub(crate) struct BuiltAnthropicRequest {
    pub body: Value,
    pub native_tool_changes: bool,
    pub provider_thinking_level: Option<String>,
}

/// Projects a semantic request into the Anthropic Messages payload.
#[cfg_attr(not(test), allow(dead_code))]
pub fn request_body(
    request: &ProviderRequest,
    mode: AnthropicMode,
) -> Result<Value, ProviderError> {
    build_request_with_env(request, mode, None, None).map(|built| built.body)
}

fn tool_spec_from_declaration(decl: &ToolDeclaration) -> ToolSpec {
    ToolSpec {
        name: decl.name.clone(),
        label: decl.name.clone(),
        description: decl.description.clone(),
        parameters: decl.parameters.clone(),
        output_schema: None,
        constrained_sampling: decl.constrained_sampling.clone(),
        execution_mode: pi_core::ToolExecutionMode::Sequential,
        prompt_snippet: None,
        prompt_guidelines: Vec::new(),
    }
}

fn deferred_tool_placeholder() -> Value {
    json!({
        "name": "__pi_deferred_placeholder__",
        "description": "Reserved placeholder. Never available. Never call this.",
        "input_schema": {"type": "object", "properties": {}, "required": []},
        "defer_loading": true
    })
}

fn is_valid_anthropic_effort(value: &str) -> bool {
    matches!(value, "low" | "medium" | "high" | "xhigh" | "max")
}

pub(crate) fn build_request_with_env(
    request: &ProviderRequest,
    mode: AnthropicMode,
    env: Option<&Environment>,
    fallback_base_url: Option<&str>,
) -> Result<BuiltAnthropicRequest, ProviderError> {
    let compat = compatibility_with_base_url(request, fallback_base_url);
    let retention = resolve_cache_retention(request.cache_retention, env);
    let has_system_tool_deltas = request.messages.iter().any(|message| {
        matches!(
            message,
            Message::System(system)
                if system.tools_added.as_ref().is_some_and(|v| !v.is_empty())
                    || system.tools_removed.as_ref().is_some_and(|v| !v.is_empty())
        )
    });
    let initial_system_msg = match request.messages.first() {
        Some(Message::System(system)) => Some(system),
        _ => None,
    };
    let initial_tools: Vec<ToolSpec> = if let Some(added) = initial_system_msg
        .and_then(|s| s.tools_added.as_ref())
        .filter(|v| !v.is_empty())
    {
        added.iter().map(tool_spec_from_declaration).collect()
    } else if !has_system_tool_deltas {
        request.tools.clone()
    } else {
        // Leading system message omitted tools_added; fall back to request.tools minus later additions.
        let later_added: HashSet<&str> = request
            .messages
            .iter()
            .skip(usize::from(initial_system_msg.is_some()))
            .filter_map(|m| match m {
                Message::System(s) => s.tools_added.as_ref(),
                _ => None,
            })
            .flatten()
            .map(|t| t.name.as_str())
            .collect();
        request
            .tools
            .iter()
            .filter(|t| !later_added.contains(t.name.as_str()))
            .cloned()
            .collect()
    };

    let native_tool_changes = compat.supports_mid_convo_system_messages
        && compat.supports_mid_convo_tool_changes
        && !initial_tools.is_empty();

    let deferred_names = if !native_tool_changes && compat.supports_tool_references {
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

    let target_provider = request
        .model_spec
        .as_ref()
        .map_or("anthropic", |spec| spec.provider.as_str());
    let target = TransformTarget::from_request(
        target_provider,
        "anthropic-messages",
        &request.model,
        request.model_spec.as_ref(),
    );
    let transformed = transform_messages(
        &request.messages,
        target,
        Some(|id: &str, _: &pi_core::AssistantMessage| normalize_anthropic_tool_call_id(id)),
    );
    let conversation_messages = if initial_system_msg.is_some() {
        &transformed[1..]
    } else {
        &transformed[..]
    };

    let reasoning_model = request.model_spec.as_ref().map_or(
        request.thinking_level != pi_core::ThinkingLevel::Off,
        |model| model.reasoning,
    );
    let thinking_disabled = reasoning_model
        && request.thinking_level == pi_core::ThinkingLevel::Off
        && request
            .model_spec
            .as_ref()
            .is_none_or(|model| model.thinking_level_map.get("off") != Some(&None));
    let effort_messages = compat.supports_mid_convo_effort && !thinking_disabled;
    let thinking_enabled = reasoning_model && request.thinking_level != pi_core::ThinkingLevel::Off;

    let mut loaded_tools = HashSet::new();
    let converted = project_messages(
        conversation_messages,
        mode,
        &compat,
        &deferred_names,
        &mut loaded_tools,
        native_tool_changes,
        effort_messages.then_some(target_provider),
    )?;
    let mut messages = converted.messages;
    let assistant_levels = converted.assistant_levels;

    let (mut tools, active_tools_count) = if native_tool_changes {
        let mut defs = initial_tools
            .iter()
            .map(|tool| tool_value(tool, mode, &compat, false))
            .collect::<Result<Vec<_>, _>>()?;
        let active_count = defs.len();
        defs.push(deferred_tool_placeholder());
        (defs, active_count)
    } else {
        let current_tools: Vec<ToolSpec> = if has_system_tool_deltas {
            SystemMessage::current_tools(&request.messages)
                .into_iter()
                .map(|decl| tool_spec_from_declaration(&decl))
                .collect()
        } else {
            request.tools.clone()
        };
        let active_count = current_tools
            .iter()
            .filter(|tool| !deferred_names.contains(&tool.name))
            .count();
        let mut defs = current_tools
            .iter()
            .filter(|tool| !deferred_names.contains(&tool.name))
            .map(|tool| tool_value(tool, mode, &compat, false))
            .collect::<Result<Vec<_>, _>>()?;
        defs.extend(
            current_tools
                .iter()
                .filter(|tool| deferred_names.contains(&tool.name))
                .map(|tool| tool_value(tool, mode, &compat, true))
                .collect::<Result<Vec<_>, _>>()?,
        );
        (defs, active_count)
    };

    let mut system = Vec::new();
    if mode == AnthropicMode::ClaudeCode {
        system.push(json!({
            "type": "text",
            "text": "You are Claude Code, Anthropic's official CLI for Claude."
        }));
    }
    let leading_system_prompt = if compat.supports_mid_convo_system_messages {
        let mut parts = Vec::new();
        if !request.system_prompt.is_empty() {
            parts.push(request.system_prompt.clone());
        }
        if let Some(head) = initial_system_msg {
            let rendered = head.render();
            if !rendered.is_empty() {
                parts.push(rendered);
            }
        }
        parts.join("\n\n")
    } else {
        SystemMessage::fold(&request.system_prompt, &request.messages)
    };
    if !leading_system_prompt.is_empty() {
        system.push(json!({"type": "text", "text": leading_system_prompt}));
    }

    let (max_tokens, budget_tokens) = compute_max_tokens_and_budget(
        request,
        thinking_enabled && !compat.force_adaptive_thinking && !effort_messages,
    );

    if retention != CacheRetention::None {
        let cache_control =
            if retention == CacheRetention::Long && compat.supports_long_cache_retention {
                json!({"type": "ephemeral", "ttl": "1h"})
            } else {
                json!({"type": "ephemeral"})
            };
        apply_cache_control(
            &mut system,
            &mut messages,
            &mut tools,
            active_tools_count,
            &cache_control,
            compat.supports_cache_control_on_tools,
        );
    }

    let active_effort =
        effort_messages.then(|| map_adaptive_effort(request).unwrap_or_else(|| "high".to_string()));
    if let Some(ref effort) = active_effort {
        messages = insert_thinking_level_messages(messages, &assistant_levels, effort);
    }

    let mut body = json!({
        "model": request.model.as_str(),
        "messages": messages,
        "max_tokens": max_tokens,
        "stream": true
    });
    if !compat.allowed_fallback_models.is_empty() {
        body["fallbacks"] = json!(
            compat
                .allowed_fallback_models
                .iter()
                .map(|fallback| json!({"model": fallback.model()}))
                .collect::<Vec<_>>()
        );
    }
    if !system.is_empty() {
        body["system"] = Value::Array(system);
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }

    let display = request.thinking_display.as_deref().unwrap_or("summarized");
    if thinking_disabled {
        body["thinking"] = json!({"type": "disabled"});
    } else if effort_messages {
        body["thinking"] = json!({
            "type": "adaptive",
            "display": display,
            "block_binding": {"prefix_mismatch_behavior": "drop_block"}
        });
        body["output_config"] = json!({"effort": "low"});
    } else if thinking_enabled {
        if compat.force_adaptive_thinking {
            body["thinking"] = json!({"type": "adaptive", "display": display});
            if let Some(effort) = map_adaptive_effort(request) {
                body["output_config"] = json!({"effort": effort});
            }
        } else {
            body["thinking"] = json!({
                "type": "enabled",
                "budget_tokens": budget_tokens.unwrap_or(1_024),
                "display": display
            });
        }
    }

    if compat.supports_temperature
        && !thinking_enabled
        && !compat.supports_mid_convo_effort
        && let Some(temperature) = request.sampling_params.get("temperature")
    {
        body["temperature"] = raw_value(temperature)?;
    }

    let metadata_user_id = request
        .metadata_user_id
        .as_deref()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            compat
                .send_session_metadata_user_id
                .then_some(request.session_id.as_deref())
                .flatten()
                .filter(|value| !value.is_empty())
        });
    if let Some(user_id) = metadata_user_id {
        body["metadata"] = json!({"user_id": user_id});
    }

    Ok(BuiltAnthropicRequest {
        body,
        native_tool_changes,
        provider_thinking_level: active_effort,
    })
}

fn compute_max_tokens_and_budget(
    request: &ProviderRequest,
    budget_thinking: bool,
) -> (u64, Option<u64>) {
    let model_max = request
        .model_spec
        .as_ref()
        .map(|model| model.max_tokens)
        .unwrap_or(16_384);
    let context_window = request
        .model_spec
        .as_ref()
        .map(|model| model.context_window)
        .unwrap_or(0);

    if !budget_thinking {
        let base = request.max_output_tokens.unwrap_or(model_max);
        let max_tokens = if request.max_output_tokens.is_none() && context_window > 0 {
            clamp_max_tokens_to_context(
                request.model_spec.as_ref(),
                &request.system_prompt,
                &request.messages,
                &request.tools,
                base,
            )
        } else {
            base
        };
        return (max_tokens, None);
    }

    if let Some(explicit_max) = request.max_output_tokens {
        let max_tokens = if context_window > 0 {
            clamp_max_tokens_to_context(
                request.model_spec.as_ref(),
                &request.system_prompt,
                &request.messages,
                &request.tools,
                explicit_max,
            )
        } else {
            explicit_max
        };
        let requested_budget = request
            .thinking_budgets
            .and_then(|budgets| budgets.for_level(request.thinking_level))
            .unwrap_or_else(|| thinking_budget(request.thinking_level))
            .min(max_tokens.saturating_sub(1_024));
        // Pi uses `thinkingBudgetTokens || 1024` at the wire boundary.
        let budget = if requested_budget == 0 {
            1_024
        } else {
            requested_budget
        };
        (max_tokens, Some(budget))
    } else {
        let (adjusted_max, adjusted_budget) = adjust_max_tokens_for_thinking(
            None,
            model_max,
            request.thinking_level,
            request.thinking_budgets.as_ref(),
        );
        let max_tokens = if context_window > 0 {
            clamp_max_tokens_to_context(
                request.model_spec.as_ref(),
                &request.system_prompt,
                &request.messages,
                &request.tools,
                adjusted_max,
            )
        } else {
            adjusted_max
        };
        let clamped_budget = adjusted_budget.min(max_tokens.saturating_sub(1_024));
        let budget = if clamped_budget == 0 {
            1_024
        } else {
            clamped_budget
        };
        (max_tokens, Some(budget))
    }
}

pub(crate) fn map_adaptive_effort(request: &ProviderRequest) -> Option<String> {
    let level = request.thinking_level;
    if level == pi_core::ThinkingLevel::Off {
        return None;
    }
    if let Some(model) = request.model_spec.as_ref()
        && let Some(mapped) = model.thinking_level_map.get(level.as_str())
    {
        return mapped.clone();
    }
    Some(
        match level {
            pi_core::ThinkingLevel::Minimal | pi_core::ThinkingLevel::Low => "low",
            pi_core::ThinkingLevel::Medium => "medium",
            pi_core::ThinkingLevel::High
            | pi_core::ThinkingLevel::XHigh
            | pi_core::ThinkingLevel::Max => "high",
            pi_core::ThinkingLevel::Off => return None,
        }
        .to_string(),
    )
}

pub(crate) fn normalize_anthropic_tool_call_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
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
    let parameters = raw_value(&tool.parameters)?;
    let schema = strict.as_ref().unwrap_or(&parameters);
    let mut input = json!({"type":"object","properties":schema.get("properties").cloned().unwrap_or_else(||json!({})),"required":schema.get("required").cloned().unwrap_or_else(||json!([]))});
    for key in ["additionalProperties", "$schema", "$defs", "definitions"] {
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

fn apply_cache_control(
    system: &mut [Value],
    messages: &mut [Value],
    tools: &mut [Value],
    active_tools_count: usize,
    cache_control: &Value,
    supports_cache_control_on_tools: bool,
) {
    for block in system {
        block["cache_control"] = cache_control.clone();
    }
    if supports_cache_control_on_tools
        && active_tools_count > 0
        && let Some(tool) = tools.get_mut(active_tools_count - 1)
    {
        tool["cache_control"] = cache_control.clone();
    }
    let Some(last_message) = messages.last_mut() else {
        return;
    };
    if !matches!(
        last_message.get("role").and_then(Value::as_str),
        Some("user" | "system")
    ) {
        return;
    }
    if let Some(text) = last_message
        .get("content")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        last_message["content"] = json!([{
            "type": "text",
            "text": text,
            "cache_control": cache_control
        }]);
        return;
    }
    if let Some(content) = last_message
        .get_mut("content")
        .and_then(Value::as_array_mut)
        && let Some(last_block) = content.last_mut()
        && matches!(
            last_block.get("type").and_then(Value::as_str),
            Some("text" | "image" | "tool_result" | "tool_addition" | "tool_removal")
        )
    {
        last_block["cache_control"] = cache_control.clone();
    }
}

pub(crate) struct AnthropicStreamOptions {
    pub mode: AnthropicMode,
    pub tool_names: Vec<String>,
    pub model_spec: Option<ModelSpec>,
    pub is_openrouter: bool,
    pub allowed_fallback_models: Vec<AnthropicFallbackModel>,
    pub provider_thinking_level: Option<String>,
    pub allow_empty_signature: bool,
    pub thread_context: Option<crate::threads::ThreadContext>,
}

/// Adapts an accepted Anthropic Messages SSE body into a semantic provider stream.
#[allow(dead_code)]
pub fn stream(
    provider: ProviderId,
    model: pi_core::ModelId,
    api: impl Into<String>,
    body: HttpBodyStream,
    signal: AbortSignal,
    mode: AnthropicMode,
) -> ProviderStream {
    stream_with_options(
        provider,
        model,
        api,
        body,
        signal,
        AnthropicStreamOptions {
            mode,
            tool_names: Vec::new(),
            model_spec: None,
            is_openrouter: false,
            allowed_fallback_models: Vec::new(),
            provider_thinking_level: None,
            allow_empty_signature: false,
            thread_context: None,
        },
    )
}

pub(crate) fn stream_with_options(
    provider: ProviderId,
    model: pi_core::ModelId,
    api: impl Into<String>,
    mut body: HttpBodyStream,
    signal: AbortSignal,
    options: AnthropicStreamOptions,
) -> ProviderStream {
    let api = api.into();
    Box::pin(stream! {
        let mut metadata = ResponseMetadata::new(provider.clone(), model.clone(), api, now_ms());
        metadata.provider_thinking_level = options.provider_thinking_level;
        yield Ok(StreamEvent::Start { metadata });
        let mut decoder = SseDecoder::new();
        let mut state = StreamState::with_options(
            options.mode,
            &model,
            provider.as_str(),
            options.tool_names,
            options.model_spec,
            options.is_openrouter,
            options.allowed_fallback_models,
            options.allow_empty_signature,
            options.thread_context,
        );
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
                        match state.consume_sse(Some(event.event.as_ref()), &event.data) {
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
                        Ok(Some(event)) => match state.consume_sse(Some(event.event.as_ref()), &event.data) {
                            Ok(events) => {
                                let done = events.iter().any(|event| matches!(event, StreamEvent::Done { .. }));
                                for event in events { yield Ok(event); }
                                if done { return; }
                            }
                            Err(error) => { yield Err(error); return; }
                        },
                        Ok(None) => {}
                        Err(error) => { yield Err(map_transport_error(error)); return; }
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

fn project_image_block(image: &ImageContent) -> Value {
    json!({
        "type": "image",
        "source": {"type": "base64", "media_type": image.mime_type, "data": image.data}
    })
}

fn project_tool_result_content(blocks: &[ContentBlock]) -> Value {
    let has_images = blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::Image(_)));
    if !has_images {
        let text = blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                ContentBlock::Thinking(text) => Some(text.thinking.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Value::String(text);
    }
    let mut parts: Vec<Value> = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(json!({"type": "text", "text": text.text})),
            ContentBlock::Image(image) => Some(project_image_block(image)),
            _ => None,
        })
        .collect();
    let has_text = parts
        .iter()
        .any(|part| part.get("type").and_then(Value::as_str) == Some("text"));
    if !has_text {
        parts.insert(0, json!({"type": "text", "text": "(see attached image)"}));
    }
    Value::Array(parts)
}

struct ConvertedAnthropicMessages {
    messages: Vec<Value>,
    assistant_levels: HashMap<usize, String>,
}

fn insert_thinking_level_messages(
    converted: Vec<Value>,
    assistant_levels: &HashMap<usize, String>,
    active_effort: &str,
) -> Vec<Value> {
    let mut out = Vec::with_capacity(converted.len() + assistant_levels.len() + 1);
    for (index, message) in converted.into_iter().enumerate() {
        if let Some(historical) = assistant_levels.get(&index) {
            out.push(json!({
                "role": "system",
                "content": [],
                "output_config": {"effort": historical}
            }));
        }
        out.push(message);
    }
    out.push(json!({
        "role": "system",
        "content": [],
        "output_config": {"effort": active_effort}
    }));
    out
}

fn render_system_update(system: &SystemMessage) -> String {
    let mut parts = vec![system.instruction_text()];
    parts.extend(system.sections.iter().map(|(name, value)| match value {
        Some(text) => format!("Updated system prompt section \"{name}\":\n\n{text}"),
        None => format!("Removed system prompt section \"{name}\"."),
    }));
    parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn project_messages(
    messages: &[Message],
    mode: AnthropicMode,
    compat: &ResolvedAnthropicMessagesCompat,
    deferred_names: &HashSet<String>,
    loaded_tools: &mut HashSet<String>,
    native_tool_changes: bool,
    managed_provider: Option<&str>,
) -> Result<ConvertedAnthropicMessages, ProviderError> {
    let mut out = Vec::new();
    let mut assistant_levels = HashMap::new();
    let mut pending_system_messages: Vec<Value> = Vec::new();
    let mut i = 0;
    while i < messages.len() {
        match &messages[i] {
            Message::System(system) => {
                if compat.supports_mid_convo_system_messages {
                    let mut blocks = Vec::new();
                    let text = render_system_update(system);
                    if !text.is_empty() {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                    if native_tool_changes {
                        let added = system.tools_added.as_deref().unwrap_or(&[]);
                        let redefined: HashSet<&str> =
                            added.iter().map(|tool| tool.name.as_str()).collect();
                        for removed in system.tools_removed.iter().flatten() {
                            if redefined.contains(removed.name.as_str()) {
                                continue;
                            }
                            blocks.push(json!({
                                "type": "tool_removal",
                                "tool": {
                                    "type": "tool_reference",
                                    "name": outbound_tool_name(&removed.name, mode)
                                }
                            }));
                        }
                        for decl in added {
                            let spec = tool_spec_from_declaration(decl);
                            let def = tool_value(&spec, mode, compat, false)?;
                            blocks.push(json!({
                                "type": "tool_addition",
                                "tool": {
                                    "type": "tool_definition",
                                    "definition": def
                                }
                            }));
                        }
                    }
                    if !blocks.is_empty() {
                        pending_system_messages.push(json!({
                            "role": "system",
                            "content": blocks
                        }));
                    }
                }
                i += 1;
            }
            Message::User(message) => {
                let blocks: Vec<Value> = message
                    .content
                    .iter()
                    .filter_map(project_user_block)
                    .collect();
                if !blocks.is_empty() {
                    out.push(json!({"role": "user", "content": blocks}));
                }
                i += 1;
            }
            Message::Custom(message) => {
                let blocks: Vec<Value> = message
                    .content
                    .clone()
                    .into_blocks()
                    .iter()
                    .filter_map(project_user_block)
                    .collect();
                if !blocks.is_empty() {
                    out.push(json!({"role": "user", "content": blocks}));
                }
                i += 1;
            }
            Message::Assistant(message) => {
                let blocks: Vec<Value> = message
                    .content
                    .iter()
                    .filter_map(|block| {
                        project_assistant_block(block, mode, compat.allow_empty_signature)
                    })
                    .collect();
                if !blocks.is_empty() {
                    out.append(&mut pending_system_messages);
                    let message_index = out.len();
                    out.push(json!({"role": "assistant", "content": blocks}));
                    if let Some(provider) = managed_provider
                        && message.api == "anthropic-messages"
                        && message.provider.as_str() == provider
                        && let Some(level) = message
                            .provider_thinking_level
                            .as_deref()
                            .filter(|level| is_valid_anthropic_effort(level))
                    {
                        assistant_levels.insert(message_index, level.to_string());
                    }
                }
                i += 1;
            }
            Message::ToolResult(_) => {
                // Merge consecutive ToolResult messages into one role:"user" turn, preserving
                // images and splitting error tool-result images to the tail of the same message (#10794).
                let mut tool_results: Vec<Value> = Vec::new();
                let mut error_images: Vec<Value> = Vec::new();
                let mut trailing_texts: Vec<Value> = Vec::new();
                while i < messages.len() {
                    let Message::ToolResult(result) = &messages[i] else {
                        break;
                    };
                    let references: Vec<Value> = result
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
                        .collect();
                    let split = split_error_tool_result_images(result);
                    let content_blocks = split
                        .as_ref()
                        .map(|s| s.content.as_slice())
                        .unwrap_or(result.content.as_slice());
                    if !references.is_empty() {
                        tool_results.push(json!({
                            "type": "tool_result",
                            "tool_use_id": result.tool_call_id.as_str(),
                            "content": Value::Array(references),
                            "is_error": result.is_error
                        }));
                        let text = content_blocks
                            .iter()
                            .filter_map(|block| match block {
                                ContentBlock::Text(text) => Some(text.text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        if !text.trim().is_empty() {
                            trailing_texts.push(json!({"type": "text", "text": text}));
                        }
                    } else {
                        tool_results.push(json!({
                            "type": "tool_result",
                            "tool_use_id": result.tool_call_id.as_str(),
                            "content": project_tool_result_content(content_blocks),
                            "is_error": result.is_error
                        }));
                    }
                    if let Some(split) = split {
                        error_images.push(json!({"type": "text", "text": split.caption}));
                        for image in &split.images {
                            error_images.push(project_image_block(image));
                        }
                    }
                    i += 1;
                }
                let mut content = tool_results;
                content.extend(error_images);
                content.extend(trailing_texts);
                out.push(json!({"role": "user", "content": content}));
            }
        }
    }
    out.append(&mut pending_system_messages);
    Ok(ConvertedAnthropicMessages {
        messages: out,
        assistant_levels,
    })
}

fn raw_value(value: &serde_json::value::RawValue) -> Result<Value, ProviderError> {
    serde_json::from_str(value.get()).map_err(|error| ProviderError::Protocol(error.to_string()))
}

fn project_user_block(block: &ContentBlock) -> Option<Value> {
    match block {
        ContentBlock::Text(text) if !text.text.trim().is_empty() => {
            Some(json!({"type": "text", "text": text.text}))
        }
        ContentBlock::Image(image) => Some(project_image_block(image)),
        _ => None,
    }
}

fn project_assistant_block(
    block: &ContentBlock,
    mode: AnthropicMode,
    allow_empty_signature: bool,
) -> Option<Value> {
    match block {
        ContentBlock::Text(text) if !text.text.trim().is_empty() => {
            Some(json!({"type": "text", "text": text.text}))
        }
        ContentBlock::Thinking(thinking) if thinking.redacted == Some(true) => Some(json!({
            "type": "redacted_thinking",
            "data": thinking.thinking_signature.clone().unwrap_or_default()
        })),
        ContentBlock::Thinking(thinking) => {
            let signature = thinking.thinking_signature.as_deref().unwrap_or_default();
            let has_signature = !signature.trim().is_empty();
            if thinking.thinking.trim().is_empty() && !has_signature {
                return None;
            }
            if !has_signature && !allow_empty_signature {
                Some(json!({"type": "text", "text": thinking.thinking}))
            } else {
                Some(json!({
                    "type": "thinking",
                    "thinking": thinking.thinking,
                    "signature": signature
                }))
            }
        }
        ContentBlock::ToolCall(call) => Some(json!({
            "type": "tool_use",
            "id": call.id.as_str(),
            "name": outbound_tool_name(&call.name, mode),
            "input": call.arguments
        })),
        _ => None,
    }
}

fn reconstruct_assistant_wire_block(
    block: &BlockState,
    allow_empty_signature: bool,
) -> Option<Value> {
    match block.kind {
        BlockKind::Text => {
            (!block.text.trim().is_empty()).then(|| json!({"type": "text", "text": block.text}))
        }
        BlockKind::Thinking if block.redacted => Some(json!({
            "type": "redacted_thinking",
            "data": block.signature
        })),
        BlockKind::Thinking => {
            let has_signature = !block.signature.trim().is_empty();
            if block.text.trim().is_empty() && !has_signature {
                return None;
            }
            if !has_signature && !allow_empty_signature {
                Some(json!({"type": "text", "text": block.text}))
            } else {
                Some(json!({
                    "type": "thinking",
                    "thinking": block.text,
                    "signature": block.signature
                }))
            }
        }
        BlockKind::Tool => {
            let input = if block.tool_args_json.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str::<Value>(&block.tool_args_json).unwrap_or_else(|_| json!({}))
            };
            Some(json!({
                "type": "tool_use",
                "id": normalize_anthropic_tool_call_id(&block.tool_id),
                "name": block.tool_name,
                "input": input
            }))
        }
        BlockKind::Unknown => None,
    }
}

#[derive(Default)]
struct BlockState {
    content_index: usize,
    kind: BlockKind,
    redacted: bool,
    text: String,
    signature: String,
    tool_id: String,
    tool_name: String,
    tool_args_json: String,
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
    completed_wire_blocks: Vec<Value>,
    next_index: usize,
    usage: Usage,
    reason: Option<StopReason>,
    error_message: Option<String>,
    saw_message_start: bool,
    closed: bool,
    mode: AnthropicMode,
    provider: String,
    requested_model: String,
    response_id: Option<String>,
    response_model: Option<String>,
    tool_names: Vec<String>,
    model_spec: Option<ModelSpec>,
    fallback_cost: Option<pi_core::ModelCost>,
    is_openrouter: bool,
    allowed_fallback_models: Vec<AnthropicFallbackModel>,
    input_transformations: Option<Vec<Value>>,
    allow_empty_signature: bool,
    thread_context: Option<crate::threads::ThreadContext>,
}

impl StreamState {
    #[cfg(test)]
    fn new(mode: AnthropicMode, model: &pi_core::ModelId) -> Self {
        Self::with_options(
            mode,
            model,
            "anthropic",
            Vec::new(),
            None,
            false,
            Vec::new(),
            false,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_options(
        mode: AnthropicMode,
        model: &pi_core::ModelId,
        provider: &str,
        tool_names: Vec<String>,
        model_spec: Option<ModelSpec>,
        is_openrouter: bool,
        allowed_fallback_models: Vec<AnthropicFallbackModel>,
        allow_empty_signature: bool,
        thread_context: Option<crate::threads::ThreadContext>,
    ) -> Self {
        Self {
            blocks: HashMap::new(),
            completed_wire_blocks: Vec::new(),
            next_index: 0,
            usage: Usage::default(),
            reason: None,
            error_message: None,
            saw_message_start: false,
            closed: false,
            mode,
            provider: provider.to_string(),
            requested_model: model.as_str().to_string(),
            response_id: None,
            response_model: None,
            tool_names,
            model_spec,
            fallback_cost: None,
            is_openrouter,
            allowed_fallback_models,
            input_transformations: None,
            allow_empty_signature,
            thread_context,
        }
    }

    fn consume_sse(
        &mut self,
        sse_event: Option<&str>,
        data: &str,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        if let Some(event_name) = sse_event {
            if event_name == "error" {
                let message = serde_json::from_str::<Value>(data)
                    .ok()
                    .and_then(|v| {
                        v.pointer("/error/message")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| data.to_string());
                return Err(ProviderError::Failure(message));
            }
            if !matches!(
                event_name,
                "message"
                    | "message_start"
                    | "message_delta"
                    | "message_stop"
                    | "content_block_start"
                    | "content_block_delta"
                    | "content_block_stop"
            ) {
                return Ok(Vec::new());
            }
        }
        self.consume(data)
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
                self.saw_message_start = true;
                if let Some(transformations) = value
                    .pointer("/message/input_transformations")
                    .and_then(Value::as_array)
                {
                    self.input_transformations = Some(transformations.clone());
                }
                let response_model = value
                    .pointer("/message/model")
                    .and_then(Value::as_str)
                    .filter(|model| *model != self.requested_model.as_str())
                    .map(str::to_string);
                self.response_model = response_model.clone();
                let response_id = value
                    .pointer("/message/id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                self.response_id = response_id.clone();
                if let Some(ref fallback_model) = response_model {
                    self.fallback_cost = self
                        .allowed_fallback_models
                        .iter()
                        .find_map(|entry| entry.cost_for(&self.provider, fallback_model))
                        .cloned();
                }
                let usage_updated = self.update_usage(value.pointer("/message/usage"));
                let patch = ResponseMetadataPatch {
                    usage: usage_updated.then(|| self.usage.clone()),
                    response_model,
                    response_id,
                    ..ResponseMetadataPatch::default()
                };
                if patch != ResponseMetadataPatch::default() {
                    events.push(StreamEvent::Metadata { patch });
                }
            }
            "content_block_start" => {
                let wire_index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                let block = value.get("content_block").unwrap_or(&Value::Null);
                let raw_kind = block
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if raw_kind == "fallback" {
                    if self.next_index > 0 {
                        return Err(ProviderError::Failure(
                            "Anthropic performed an unsupported mid-output model fallback"
                                .to_string(),
                        ));
                    }
                    return Ok(events);
                }
                // Only allocate a content_index for recognized semantic block types so
                // unknown blocks (e.g. server_tool_use) never leave gaps for StreamAssembler.
                let kind = match raw_kind {
                    "text" => BlockKind::Text,
                    "thinking" | "redacted_thinking" => BlockKind::Thinking,
                    "tool_use" => BlockKind::Tool,
                    _ => return Ok(events),
                };
                let index = self.next_index;
                self.next_index += 1;
                match kind {
                    BlockKind::Text => {
                        events.push(StreamEvent::TextStart {
                            content_index: index,
                        });
                        if let Some(initial) = block
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            events.push(StreamEvent::TextDelta {
                                content_index: index,
                                delta: initial.to_string(),
                            });
                        }
                    }
                    BlockKind::Thinking => {
                        events.push(StreamEvent::ThinkingStart {
                            content_index: index,
                        });
                        if raw_kind == "redacted_thinking" {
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
                        } else if let Some(initial) = block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            events.push(StreamEvent::ThinkingDelta {
                                content_index: index,
                                delta: initial.to_string(),
                            });
                        }
                    }
                    BlockKind::Tool => {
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
                                &self.tool_names,
                            ),
                        });
                    }
                    BlockKind::Unknown => unreachable!(),
                }
                let signature = if raw_kind == "redacted_thinking" {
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
                let initial_text = match kind {
                    BlockKind::Text => block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    BlockKind::Thinking if raw_kind != "redacted_thinking" => block
                        .get("thinking")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    _ => String::new(),
                };
                let tool_id = if kind == BlockKind::Tool {
                    block
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                } else {
                    String::new()
                };
                let tool_name = if kind == BlockKind::Tool {
                    block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                } else {
                    String::new()
                };
                self.blocks.insert(
                    wire_index,
                    BlockState {
                        content_index: index,
                        kind,
                        redacted: raw_kind == "redacted_thinking",
                        text: initial_text,
                        signature,
                        tool_id,
                        tool_name,
                        tool_args_json: String::new(),
                    },
                );
            }
            "content_block_delta" => {
                let wire_index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(block) = self.blocks.get_mut(&wire_index) {
                    let delta = value.get("delta").unwrap_or(&Value::Null);
                    match block.kind {
                        BlockKind::Text => {
                            if let Some(text) = delta.get("text").and_then(Value::as_str) {
                                block.text.push_str(text);
                                events.push(StreamEvent::TextDelta {
                                    content_index: block.content_index,
                                    delta: text.to_string(),
                                });
                            }
                        }
                        BlockKind::Thinking => {
                            if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                                block.text.push_str(text);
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
                                block.tool_args_json.push_str(json);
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
                    if self.thread_context.is_some()
                        && let Some(wire_block) =
                            reconstruct_assistant_wire_block(&block, self.allow_empty_signature)
                    {
                        self.completed_wire_blocks.push(wire_block);
                    }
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
                if let Some(transformations) =
                    value.get("input_transformations").and_then(Value::as_array)
                {
                    self.input_transformations = Some(transformations.clone());
                }
                let usage_updated = self.update_usage(value.get("usage"));
                let mut raw_stop_reason = None;
                if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    let stop_details = value.pointer("/delta/stop_details");
                    let (mapped, error_msg) = map_stop_reason(reason, stop_details)?;
                    self.reason = Some(mapped);
                    if let Some(msg) = error_msg {
                        self.error_message = Some(msg);
                    }
                    raw_stop_reason = Some(reason.to_string());
                }
                let patch = ResponseMetadataPatch {
                    usage: usage_updated.then(|| self.usage.clone()),
                    raw_stop_reason,
                    ..ResponseMetadataPatch::default()
                };
                if patch != ResponseMetadataPatch::default() {
                    events.push(StreamEvent::Metadata { patch });
                }
            }
            "message_stop" => {
                self.closed = true;
                if let Some(diagnostic) = self.take_input_transformations_diagnostic() {
                    events.push(StreamEvent::Metadata {
                        patch: ResponseMetadataPatch {
                            diagnostics: Some(vec![diagnostic]),
                            ..Default::default()
                        },
                    });
                }
                let Some(reason) = self.reason else {
                    return Err(ProviderError::Protocol(
                        "Anthropic stream ended without a stop reason".to_string(),
                    ));
                };
                if reason == StopReason::Error {
                    return Err(ProviderError::Failure(
                        self.error_message
                            .take()
                            .unwrap_or_else(|| "Anthropic request failed".to_string()),
                    ));
                }
                if let Some(thread_ctx) = self.thread_context.take()
                    && let Some(ref reply_id) = self.response_id
                    && self.response_model.is_none()
                {
                    let reply_msg = (!self.completed_wire_blocks.is_empty()).then(|| {
                        json!({
                            "role": "assistant",
                            "content": std::mem::take(&mut self.completed_wire_blocks)
                        })
                    });
                    thread_ctx.record_reply(reply_id, reply_msg);
                }
                events.push(StreamEvent::Done {
                    reason,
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

    fn take_input_transformations_diagnostic(
        &mut self,
    ) -> Option<Arc<serde_json::value::RawValue>> {
        let transformations = self.input_transformations.take()?;
        if transformations.is_empty() {
            return None;
        }
        let entries: Vec<Value> = transformations
            .into_iter()
            .map(|entry| {
                json!({
                    "type": entry.get("type").cloned().unwrap_or(Value::Null),
                    "path": entry.get("path").cloned().unwrap_or(Value::Null),
                    "reason": entry.get("reason").cloned().unwrap_or(Value::Null),
                })
            })
            .collect();
        let diagnostic = json!({
            "type": "anthropic_input_transformations",
            "timestamp": now_ms(),
            "details": {
                "transformations": entries
            }
        });
        serde_json::to_vec(&diagnostic)
            .ok()
            .and_then(|bytes| pi_core::json::parse_raw_value(&bytes).ok())
    }

    fn update_usage(&mut self, usage: Option<&Value>) -> bool {
        let Some(usage) = usage else {
            return false;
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
        // Preserve previously reported reasoning tokens when a later delta omits them.
        if let Some(value) = usage
            .pointer("/output_tokens_details/thinking_tokens")
            .and_then(Value::as_u64)
        {
            self.usage.reasoning = Some(value);
        }
        self.usage.total_tokens =
            self.usage.input + self.usage.output + self.usage.cache_read + self.usage.cache_write;

        if let Some(fallback_cost) = &self.fallback_cost {
            let mut cost = fallback_cost.calculate(&self.usage);
            // Lock fallback pricing so runtime/models.json does not overwrite with primary model rates.
            cost.total_from_provider = Some(true);
            self.usage.cost = cost;
        } else if let Some(spec) = &self.model_spec {
            self.usage.cost = spec.cost.calculate(&self.usage);
        }
        if self.is_openrouter {
            apply_openrouter_reported_cost(&mut self.usage, usage);
        }
        true
    }

    fn finish(&mut self) -> Result<Vec<StreamEvent>, ProviderError> {
        if self.closed {
            return Ok(Vec::new());
        }
        self.closed = true;
        if self.saw_message_start {
            return Err(ProviderError::Protocol(
                "Anthropic stream ended before message_stop".to_string(),
            ));
        }
        Err(ProviderError::Protocol(
            "Anthropic stream ended without a stop reason".to_string(),
        ))
    }
}

const CLAUDE_CODE_TOOLS: [&str; 17] = [
    "Read",
    "Write",
    "Edit",
    "Bash",
    "Grep",
    "Glob",
    "AskUserQuestion",
    "EnterPlanMode",
    "ExitPlanMode",
    "KillShell",
    "NotebookEdit",
    "Skill",
    "Task",
    "TaskOutput",
    "TodoWrite",
    "WebFetch",
    "WebSearch",
];

pub(crate) fn outbound_tool_name(name: &str, mode: AnthropicMode) -> String {
    if mode != AnthropicMode::ClaudeCode {
        return name.to_string();
    }
    CLAUDE_CODE_TOOLS
        .iter()
        .find(|canonical| canonical.eq_ignore_ascii_case(name))
        .map_or_else(|| name.to_string(), |canonical| (*canonical).to_string())
}

fn inbound_tool_name(name: &str, mode: AnthropicMode, request_tools: &[String]) -> String {
    if mode != AnthropicMode::ClaudeCode {
        return name.to_string();
    }
    if let Some(matched) = request_tools
        .iter()
        .find(|tool| tool.eq_ignore_ascii_case(name))
    {
        return matched.clone();
    }
    name.to_string()
}

fn map_stop_reason(
    reason: &str,
    stop_details: Option<&Value>,
) -> Result<(StopReason, Option<String>), ProviderError> {
    match reason {
        "end_turn" | "pause_turn" | "stop_sequence" => Ok((StopReason::Stop, None)),
        "tool_use" => Ok((StopReason::ToolUse, None)),
        "max_tokens" | "model_context_window_exceeded" => Ok((StopReason::Length, None)),
        "refusal" => {
            let explanation = stop_details
                .and_then(|details| details.get("explanation"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("The model refused to complete the request");
            Ok((StopReason::Error, Some(explanation.to_string())))
        }
        "sensitive" => Ok((
            StopReason::Error,
            Some("Provider stopped with: sensitive".to_string()),
        )),
        other => Err(ProviderError::Protocol(format!(
            "Unhandled stop reason: {other}"
        ))),
    }
}

fn map_transport_error(error: TransportError) -> ProviderError {
    error.into_provider_error()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_core::{ModelId, ThinkingLevel, ToolExecutionMode, ToolSpec, UserMessage};

    fn raw(value: &impl serde::Serialize) -> std::sync::Arc<serde_json::value::RawValue> {
        pi_core::json::parse_raw_value(&serde_json::to_vec(value).unwrap()).unwrap()
    }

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
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let mut compat = compatibility(&request);
        compat.supports_strict_tools = true;
        let mut tool = ToolSpec {
            name: "read".into(),
            label: String::new(),
            description: String::new(),
            parameters: raw(
                &json!({"type":"object","properties":{"line":{"type":"integer","minimum":1}}}),
            ),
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
        tool.parameters = raw(
            &json!({"type":"object","properties":{"value":{"$ref":"#/$defs/value"}},"$defs":{"value":{"type":"string"}},"additionalProperties":false,"anyOf":[]}),
        );
        let body = tool_value(&tool, AnthropicMode::Standard, &compat, false).unwrap();
        let parameters: Value = serde_json::from_str(tool.parameters.get()).unwrap();
        assert_eq!(body["input_schema"]["$defs"], parameters["$defs"]);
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
        model.compat = Some(raw(&json!({"forceAdaptiveThinking": true})));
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
                parameters: raw(&json!({"type": "object"})),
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
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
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
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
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
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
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

    #[test]
    fn merges_consecutive_tool_results_preserves_images_splits_error_images_and_normalizes_ids() {
        let mut model = ModelSpec::new(
            "anthropic",
            "claude-sonnet-4-6",
            "Claude Sonnet 4.6",
            "anthropic-messages",
        );
        model.input = vec![pi_core::ModelInput::Text, pi_core::ModelInput::Image];
        let foreign_assistant: Message = serde_json::from_value(json!({
            "role": "assistant",
            "content": [
                {"type": "thinking", "thinking": "foreign thought", "thinkingSignature": "sig"},
                {"type": "toolCall", "id": "call_1|fc_1", "name": "read", "arguments": {}},
                {"type": "toolCall", "id": "call_2|fc_2", "name": "screenshot", "arguments": {}}
            ],
            "provider": "openai",
            "api": "openai-responses",
            "model": "gpt-6.2-sol",
            "usage": Usage::default(),
            "stopReason": "toolUse",
            "timestamp": 1
        }))
        .unwrap();
        let ok_img_result: Message = serde_json::from_value(json!({
            "role": "toolResult",
            "toolCallId": "call_1|fc_1",
            "toolName": "read",
            "content": [{"type": "image", "data": "AAAA", "mimeType": "image/png"}],
            "isError": false,
            "timestamp": 2
        }))
        .unwrap();
        let err_img_result: Message = serde_json::from_value(json!({
            "role": "toolResult",
            "toolCallId": "call_2|fc_2",
            "toolName": "screenshot",
            "content": [
                {"type": "text", "text": "failed"},
                {"type": "image", "data": "BBBB", "mimeType": "image/png"}
            ],
            "isError": true,
            "timestamp": 3
        }))
        .unwrap();

        let req = ProviderRequest {
            model: model.id.clone(),
            model_spec: Some(model),
            system_prompt: String::new(),
            messages: vec![
                Message::User(UserMessage::text("go", 0)),
                foreign_assistant,
                ok_img_result,
                err_img_result,
            ],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            thinking_budgets: None,
            max_output_tokens: None,
            cache_retention: Some(CacheRetention::Short),
            headers: Default::default(),
            sampling_params: Default::default(),
            session_id: Some("sess-1".into()),
            service_tier: None,
            thinking_display: None,
            metadata_user_id: Some("user-42".into()),
        };
        let body = request_body(&req, AnthropicMode::Standard).unwrap();
        assert_eq!(body["metadata"]["user_id"], "user-42");
        assert_eq!(body["max_tokens"], 16_384);
        let msgs = body["messages"].as_array().unwrap();
        // user + assistant + SINGLE merged tool_result user message
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1]["content"].as_array().unwrap().len(), 2);
        assert_eq!(msgs[1]["content"][0]["id"], "call_1_fc_1");
        let merged = msgs[2]["content"].as_array().unwrap();
        // Two tool_result blocks + error caption + error image
        assert_eq!(merged.len(), 4);
        assert_eq!(merged[0]["type"], "tool_result");
        assert_eq!(merged[0]["tool_use_id"], "call_1_fc_1");
        assert_eq!(merged[0]["content"][0]["text"], "(see attached image)");
        assert_eq!(merged[0]["content"][1]["type"], "image");
        assert_eq!(merged[1]["type"], "tool_result");
        assert_eq!(merged[1]["tool_use_id"], "call_2_fc_2");
        assert_eq!(merged[1]["is_error"], true);
        assert_eq!(merged[2]["type"], "text");
        assert!(merged[2]["text"].as_str().unwrap().contains("call_2_fc_2"));
        assert_eq!(merged[3]["type"], "image");
        // Cache control lands on trailing image block of last user message!
        assert_eq!(merged[3]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn adaptive_effort_fallbacks_metadata_opt_in_and_stream_edge_cases() {
        let mut model = ModelSpec::new(
            "anthropic",
            "claude-sonnet-4-6",
            "Claude Sonnet 4.6",
            "anthropic-messages",
        );
        model.reasoning = true;
        model.max_tokens = 128_000;
        model.compat = Some(raw(&json!({
            "forceAdaptiveThinking": true,
            "sendSessionMetadataUserId": true
        })));
        let mut req = ProviderRequest {
            model: model.id.clone(),
            model_spec: Some(model),
            system_prompt: String::new(),
            messages: vec![Message::User(UserMessage::text("hi", 0))],
            tools: vec![],
            thinking_level: ThinkingLevel::Minimal,
            thinking_budgets: None,
            max_output_tokens: None,
            cache_retention: None,
            headers: Default::default(),
            sampling_params: Default::default(),
            session_id: Some("ferry-sess".into()),
            service_tier: None,
            thinking_display: Some("omitted".into()),
            metadata_user_id: None,
        };
        let body = request_body(&req, AnthropicMode::Standard).unwrap();
        assert_eq!(body["output_config"]["effort"], "low");
        assert_eq!(body["thinking"]["display"], "omitted");
        assert_eq!(body["metadata"]["user_id"], "ferry-sess");

        req.thinking_level = ThinkingLevel::XHigh;
        let body = request_body(&req, AnthropicMode::Standard).unwrap();
        assert_eq!(body["output_config"]["effort"], "high");

        // Unknown/fallback content_block_start before output does not shift content_index!
        let mut state = StreamState::with_options(
            AnthropicMode::ClaudeCode,
            &ModelId::new("claude-sonnet-4-6"),
            "anthropic",
            vec!["glob".into(), "read".into()],
            None,
            false,
            vec![],
            false,
            None,
        );
        state
            .consume_sse(Some("ping"), "not even json")
            .expect("ping ignored");
        let fallback_ok = state
            .consume_sse(
                Some("content_block_start"),
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"fallback"}}"#,
            )
            .unwrap();
        assert!(fallback_ok.is_empty());
        let tool_start = state
            .consume_sse(
                Some("content_block_start"),
                r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t1","name":"Glob"}}"#,
            )
            .unwrap();
        assert!(matches!(
            &tool_start[0],
            StreamEvent::ToolCallStart { content_index: 0, name, .. } if name == "glob"
        ));
        // Mid-output fallback fails cleanly
        assert!(
            state
                .consume_sse(
                    Some("content_block_start"),
                    r#"{"type":"content_block_start","index":2,"content_block":{"type":"fallback"}}"#,
                )
                .is_err()
        );

        // Refusal stop_reason surfaces explanation as error on message_stop
        let mut refusal_state = StreamState::new(AnthropicMode::Standard, &ModelId::new("claude"));
        refusal_state
            .consume(r#"{"type":"message_start","message":{"id":"m1","model":"claude","usage":{"input_tokens":10}}}"#)
            .unwrap();
        refusal_state
            .consume(r#"{"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"explanation":"safety policy"}},"usage":{"output_tokens":5,"output_tokens_details":{"thinking_tokens":3}}}"#)
            .unwrap();
        // Subsequent delta without thinking_tokens preserves prior reasoning = Some(3)
        refusal_state
            .consume(r#"{"type":"message_delta","delta":{},"usage":{"output_tokens":6}}"#)
            .unwrap();
        assert_eq!(refusal_state.usage.reasoning, Some(3));
        let err = refusal_state
            .consume(r#"{"type":"message_stop"}"#)
            .unwrap_err();
        assert!(err.to_string().contains("safety policy"));

        // Truncated stream without message_stop errors on finish()
        let mut trunc = StreamState::new(AnthropicMode::Standard, &ModelId::new("claude"));
        trunc
            .consume(r#"{"type":"message_start","message":{"id":"m2","model":"claude","usage":{"input_tokens":1}}}"#)
            .unwrap();
        assert!(trunc.finish().is_err());
    }

    #[test]
    fn mid_convo_system_tool_changes_and_effort_match_pi_wire_format() {
        let mut model = ModelSpec::new(
            "anthropic",
            "claude-opus-5",
            "Claude Opus 5",
            "anthropic-messages",
        );
        model.reasoning = true;
        model.max_tokens = 128_000;
        model.compat = Some(raw(&json!({
            "forceAdaptiveThinking": true,
            "supportsMidConvoSystemMessages": true,
            "supportsMidConvoToolChanges": true,
            "supportsMidConvoEffort": true
        })));
        let read_decl = ToolDeclaration {
            name: "read".into(),
            description: "Read file".into(),
            parameters: raw(&json!({"type": "object", "properties": {}})),
            constrained_sampling: None,
        };
        let grep_decl = ToolDeclaration {
            name: "grep".into(),
            description: "Grep files".into(),
            parameters: raw(&json!({"type": "object", "properties": {}})),
            constrained_sampling: None,
        };
        let assistant1: Message = serde_json::from_value(json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "done"}],
            "provider": "anthropic",
            "api": "anthropic-messages",
            "model": "claude-opus-5",
            "usage": Usage::default(),
            "stopReason": "stop",
            "timestamp": 10,
            "providerThinkingLevel": "medium"
        }))
        .unwrap();

        let req = ProviderRequest {
            model: model.id.clone(),
            model_spec: Some(model),
            system_prompt: "base prompt".into(),
            messages: vec![
                Message::System(SystemMessage {
                    content: vec![ContentBlock::Text(pi_core::TextContent::new(
                        "initial context",
                    ))],
                    sections: Vec::new(),
                    tools_added: Some(vec![read_decl.clone()]),
                    tools_removed: None,
                    timestamp_ms: 0,
                }),
                Message::User(UserMessage::text("turn 1", 1)),
                assistant1,
                Message::System(SystemMessage {
                    content: vec![ContentBlock::Text(pi_core::TextContent::new(
                        "mid-convo notice",
                    ))],
                    sections: Vec::new(),
                    tools_added: Some(vec![grep_decl.clone()]),
                    tools_removed: Some(vec![pi_core::ToolReference {
                        name: "read".into(),
                    }]),
                    timestamp_ms: 2,
                }),
                Message::User(UserMessage::text("turn 2", 3)),
            ],
            tools: vec![tool_spec_from_declaration(&grep_decl)],
            thinking_level: ThinkingLevel::High,
            thinking_budgets: None,
            max_output_tokens: None,
            cache_retention: Some(CacheRetention::Short),
            headers: Default::default(),
            sampling_params: Default::default(),
            session_id: None,
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let built = build_request_with_env(&req, AnthropicMode::Standard, None, None).unwrap();
        assert!(built.native_tool_changes);
        assert_eq!(built.provider_thinking_level.as_deref(), Some("high"));

        // Top-level tools keeps initial tool with cache_control + DEFERRED_TOOL_PLACEHOLDER
        let tools = built.body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "read");
        assert_eq!(tools[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(tools[1]["name"], "__pi_deferred_placeholder__");
        assert_eq!(tools[1]["defer_loading"], true);

        // Adaptive block_binding + fixed top-level effort "low"
        assert_eq!(built.body["thinking"]["type"], "adaptive");
        assert_eq!(
            built.body["thinking"]["block_binding"]["prefix_mismatch_behavior"],
            "drop_block"
        );
        assert_eq!(built.body["output_config"]["effort"], "low");

        // Messages contain native role="system" for mid-convo notice + tool_addition/tool_removal
        // plus mid-convo effort markers ("medium" before assistant1, "high" at the end).
        let msgs = built.body["messages"].as_array().unwrap();
        let has_mid_system_notice = msgs.iter().any(|m| {
            m["role"] == "system"
                && m["content"].as_array().is_some_and(|blocks| {
                    blocks.iter().any(|b| {
                        b["type"] == "tool_addition"
                            && b["tool"]["definition"]["name"] == "grep"
                            && b["cache_control"]["type"] == "ephemeral"
                    }) && blocks
                        .iter()
                        .any(|b| b["type"] == "tool_removal" && b["tool"]["name"] == "read")
                })
        });
        assert!(has_mid_system_notice, "messages={msgs:?}");
        let effort_markers: Vec<&str> = msgs
            .iter()
            .filter_map(|m| {
                (m["role"] == "system")
                    .then(|| m["output_config"]["effort"].as_str())
                    .flatten()
            })
            .collect();
        assert_eq!(effort_markers, vec!["medium", "high"]);
    }
}
