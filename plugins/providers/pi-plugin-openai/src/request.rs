use std::collections::{BTreeMap, HashSet};

use pi_core::{
    ContentBlock, Environment, Message, ModelSpec, SystemMessage, ThinkingLevel, ToolDeclaration,
    ToolSpec,
};
use pi_plugin::{CacheRetention, ProviderRequest};
use pi_provider::{
    TransformTarget, clamp_prompt_cache_key, resolve_cache_retention, resolve_sampling_params,
    transform_messages,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::completions_reasoning::{CompletionsThinkingSignature, resolve_reasoning_replay};
use crate::responses::PromptCacheKeyMode;

pub(crate) mod raw_payload_adapter {
    use std::sync::Arc;

    use pi_core::json::parse_raw_value;
    use pi_plugin::ProviderError;
    use serde_json::value::RawValue;

    pub(crate) fn build_request(encoded: Vec<u8>) -> Result<Arc<RawValue>, ProviderError> {
        parse_raw_value(&encoded).map_err(|error| ProviderError::Protocol(error.to_string()))
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OpenAiCompletionsCompat {
    pub supports_store: Option<bool>,
    pub supports_developer_role: Option<bool>,
    pub supports_reasoning_effort: Option<bool>,
    pub supports_usage_in_streaming: Option<bool>,
    pub supports_finish_reason: Option<bool>,
    pub max_tokens_field: Option<MaxTokensField>,
    pub requires_tool_result_name: Option<bool>,
    pub requires_assistant_after_tool_result: Option<bool>,
    pub requires_non_null_assistant_content: Option<bool>,
    pub requires_tools_with_tool_history: Option<bool>,
    pub requires_thinking_as_text: Option<bool>,
    pub requires_reasoning_content_on_assistant_messages: Option<bool>,
    pub thinking_format: Option<ThinkingFormat>,
    pub chat_template_kwargs: Option<BTreeMap<String, Value>>,
    pub chat_template_args: Option<BTreeMap<String, Value>>,
    pub cache_control_format: Option<CacheControlFormat>,
    pub open_router_routing: Option<Value>,
    pub vercel_gateway_routing: Option<VercelGatewayRouting>,
    pub zai_tool_stream: Option<bool>,
    pub supports_thinking_token_budget: Option<bool>,
    pub thinking_token_budget_field: Option<ThinkingTokenBudgetField>,
    #[serde(rename = "supportsOpenAIGrammarTools")]
    pub supports_open_ai_grammar_tools: Option<bool>,
    pub supports_strict_mode: Option<bool>,
    pub send_session_affinity_headers: Option<bool>,
    pub deferred_tools_mode: Option<DeferredToolsMode>,
    pub session_affinity_format: Option<SessionAffinityFormat>,
    pub supports_long_cache_retention: Option<bool>,
    pub prompt_cache_key_mode: Option<PromptCacheKeyMode>,
    pub vllm_priority: Option<i64>,
    pub supports_mid_convo_system_messages: Option<bool>,
    pub supports_mid_convo_tool_additions: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    #[default]
    MaxCompletionTokens,
    MaxTokens,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ThinkingFormat {
    #[default]
    Openai,
    Openrouter,
    Together,
    Baseten,
    Deepseek,
    Zai,
    Qwen,
    ChatTemplate,
    QwenChatTemplate,
    StringThinking,
    AntLing,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CacheControlFormat {
    Anthropic,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DeferredToolsMode {
    Kimi,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SessionAffinityFormat {
    #[default]
    Openai,
    OpenaiNosession,
    Openrouter,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub enum ThinkingTokenBudgetField {
    #[serde(rename = "thinking_token_budget")]
    TokenBudget,
    #[serde(rename = "thinking_budget")]
    Budget,
    #[serde(rename = "thinking_budget_tokens")]
    BudgetTokens,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VercelGatewayRouting {
    pub only: Option<Vec<String>>,
    pub order: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedOpenAiCompletionsCompat {
    supports_store: bool,
    supports_developer_role: bool,
    supports_reasoning_effort: bool,
    supports_usage_in_streaming: bool,
    pub(crate) supports_finish_reason: bool,
    max_tokens_field: MaxTokensField,
    requires_tool_result_name: bool,
    requires_assistant_after_tool_result: bool,
    requires_non_null_assistant_content: bool,
    requires_tools_with_tool_history: bool,
    requires_thinking_as_text: bool,
    requires_reasoning_content_on_assistant_messages: bool,
    thinking_format: ThinkingFormat,
    chat_template_kwargs: BTreeMap<String, Value>,
    chat_template_args: BTreeMap<String, Value>,
    cache_control_format: Option<CacheControlFormat>,
    open_router_routing: Option<Value>,
    vercel_gateway_routing: Option<VercelGatewayRouting>,
    zai_tool_stream: bool,
    supports_thinking_token_budget: bool,
    thinking_token_budget_field: Option<ThinkingTokenBudgetField>,
    supports_strict_mode: bool,
    pub(crate) supports_open_ai_grammar_tools: bool,
    send_session_affinity_headers: bool,
    deferred_tools_mode: Option<DeferredToolsMode>,
    session_affinity_format: SessionAffinityFormat,
    supports_long_cache_retention: bool,
    prompt_cache_key_mode: PromptCacheKeyMode,
    vllm_priority: Option<i64>,
    supports_mid_convo_system_messages: bool,
    supports_mid_convo_tool_additions: bool,
}

impl ResolvedOpenAiCompletionsCompat {
    pub(crate) fn for_request(request: &ProviderRequest) -> Self {
        let detected = detect_compat(request.model_spec.as_ref());
        let configured = request
            .model_spec
            .as_ref()
            .and_then(|model| model.compat.clone())
            .and_then(|value| serde_json::from_str::<OpenAiCompletionsCompat>(value.get()).ok())
            .unwrap_or_default();
        Self {
            supports_store: configured.supports_store.unwrap_or(detected.supports_store),
            supports_developer_role: configured
                .supports_developer_role
                .unwrap_or(detected.supports_developer_role),
            supports_reasoning_effort: configured
                .supports_reasoning_effort
                .unwrap_or(detected.supports_reasoning_effort),
            supports_usage_in_streaming: configured
                .supports_usage_in_streaming
                .unwrap_or(detected.supports_usage_in_streaming),
            supports_finish_reason: configured
                .supports_finish_reason
                .unwrap_or(detected.supports_finish_reason),
            max_tokens_field: configured
                .max_tokens_field
                .unwrap_or(detected.max_tokens_field),
            requires_tool_result_name: configured
                .requires_tool_result_name
                .unwrap_or(detected.requires_tool_result_name),
            requires_assistant_after_tool_result: configured
                .requires_assistant_after_tool_result
                .unwrap_or(detected.requires_assistant_after_tool_result),
            requires_non_null_assistant_content: configured
                .requires_non_null_assistant_content
                .unwrap_or(detected.requires_non_null_assistant_content),
            requires_tools_with_tool_history: configured
                .requires_tools_with_tool_history
                .unwrap_or(detected.requires_tools_with_tool_history),
            requires_thinking_as_text: configured
                .requires_thinking_as_text
                .unwrap_or(detected.requires_thinking_as_text),
            requires_reasoning_content_on_assistant_messages: configured
                .requires_reasoning_content_on_assistant_messages
                .unwrap_or(detected.requires_reasoning_content_on_assistant_messages),
            thinking_format: match configured.thinking_format {
                Some(ThinkingFormat::AntLing) => ThinkingFormat::Deepseek,
                Some(format) => format,
                None => detected.thinking_format,
            },
            chat_template_kwargs: configured
                .chat_template_kwargs
                .unwrap_or(detected.chat_template_kwargs),
            chat_template_args: configured
                .chat_template_args
                .unwrap_or(detected.chat_template_args),
            cache_control_format: configured
                .cache_control_format
                .or(detected.cache_control_format),
            open_router_routing: configured.open_router_routing,
            vercel_gateway_routing: configured
                .vercel_gateway_routing
                .or(detected.vercel_gateway_routing),
            zai_tool_stream: configured
                .zai_tool_stream
                .unwrap_or(detected.zai_tool_stream),
            supports_thinking_token_budget: configured
                .supports_thinking_token_budget
                .unwrap_or(detected.supports_thinking_token_budget),
            thinking_token_budget_field: configured
                .thinking_token_budget_field
                .or(detected.thinking_token_budget_field)
                .or_else(|| {
                    configured
                        .supports_thinking_token_budget
                        .unwrap_or(detected.supports_thinking_token_budget)
                        .then_some(ThinkingTokenBudgetField::TokenBudget)
                }),
            supports_open_ai_grammar_tools: configured
                .supports_open_ai_grammar_tools
                .unwrap_or(false),
            supports_strict_mode: configured
                .supports_strict_mode
                .unwrap_or(detected.supports_strict_mode),
            send_session_affinity_headers: configured
                .send_session_affinity_headers
                .unwrap_or(detected.send_session_affinity_headers),
            deferred_tools_mode: configured
                .deferred_tools_mode
                .or(detected.deferred_tools_mode),
            session_affinity_format: configured
                .session_affinity_format
                .unwrap_or(detected.session_affinity_format),
            supports_long_cache_retention: configured
                .supports_long_cache_retention
                .unwrap_or(detected.supports_long_cache_retention),
            prompt_cache_key_mode: configured
                .prompt_cache_key_mode
                .unwrap_or(detected.prompt_cache_key_mode),
            vllm_priority: configured.vllm_priority.or(detected.vllm_priority),
            supports_mid_convo_system_messages: configured
                .supports_mid_convo_system_messages
                .unwrap_or(detected.supports_mid_convo_system_messages),
            supports_mid_convo_tool_additions: configured
                .supports_mid_convo_tool_additions
                .unwrap_or(detected.supports_mid_convo_tool_additions),
        }
    }
}

#[cfg(test)]
pub(crate) fn request_body(request: &ProviderRequest) -> Result<Value, pi_plugin::ProviderError> {
    request_body_with_env(request, None)
}

pub(crate) fn request_body_with_env(
    request: &ProviderRequest,
    env: Option<&Environment>,
) -> Result<Value, pi_plugin::ProviderError> {
    let compat = ResolvedOpenAiCompletionsCompat::for_request(request);
    let retention = resolve_cache_retention(request.cache_retention, env);
    let (mut messages, top_level_tools) = build_messages_and_tools(request, &compat)?;
    let mut tools = top_level_tools
        .iter()
        .map(|tool| tool_value(tool, &compat))
        .collect::<Result<Vec<_>, _>>()?;
    let mut body = json!({
        "model": request.model.as_str(),
        "messages": messages,
        "stream": true
    });
    if compat.supports_usage_in_streaming {
        body["stream_options"] = json!({"include_usage": true});
    }
    if compat.supports_store {
        body["store"] = Value::Bool(false);
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools.clone());
        if compat.zai_tool_stream {
            body["tool_stream"] = Value::Bool(true);
        }
    } else if compat.requires_tools_with_tool_history && has_tool_history(&request.messages) {
        // Anthropic-compatible proxies can require a tools field while
        // replaying tool calls even when no tools are currently active.
        body["tools"] = Value::Array(Vec::new());
    }
    if let Some(max_output_tokens) = request.max_output_tokens {
        body[match compat.max_tokens_field {
            MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
            MaxTokensField::MaxTokens => "max_tokens",
        }] = Value::from(max_output_tokens);
    }
    if let Some(priority) = compat.vllm_priority {
        body["priority"] = Value::from(priority);
    }
    let thinking_budget = thinking_budget(request);
    apply_thinking(request, &compat, thinking_budget, &mut body);
    if let (Some(field), Some(budget)) = (compat.thinking_token_budget_field, thinking_budget) {
        body[field.as_str()] = Value::from(budget);
    }
    if let Some(routing) = &compat.open_router_routing {
        body["provider"] = routing.clone();
    }
    if let Some(routing) = &compat.vercel_gateway_routing {
        let mut gateway = serde_json::Map::new();
        if let Some(only) = &routing.only {
            gateway.insert("only".to_string(), json!(only));
        }
        if let Some(order) = &routing.order {
            gateway.insert("order".to_string(), json!(order));
        }
        if !gateway.is_empty() {
            body["providerOptions"] = json!({"gateway": gateway});
        }
    }
    if compat.cache_control_format == Some(CacheControlFormat::Anthropic)
        && retention != CacheRetention::None
    {
        let cache_control =
            if retention == CacheRetention::Long && compat.supports_long_cache_retention {
                json!({"type": "ephemeral", "ttl": "1h"})
            } else {
                json!({"type": "ephemeral"})
            };
        apply_anthropic_cache_control(&mut messages, &mut tools, &cache_control);
        body["messages"] = Value::Array(messages);
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools);
        }
    }
    let is_openai_host = request
        .model_spec
        .as_ref()
        .and_then(|model| model.base_url.as_deref())
        .is_some_and(|base_url| base_url.contains("api.openai.com"));
    let supports_prompt_cache_key = match compat.prompt_cache_key_mode {
        PromptCacheKeyMode::Enabled => true,
        PromptCacheKeyMode::Disabled => false,
        PromptCacheKeyMode::Auto => {
            is_openai_host
                || (retention == CacheRetention::Long && compat.supports_long_cache_retention)
        }
    };
    if retention != CacheRetention::None
        && supports_prompt_cache_key
        && let Some(session_id) = &request.session_id
    {
        body["prompt_cache_key"] = Value::String(clamp_prompt_cache_key(session_id));
    }
    if retention == CacheRetention::Long && compat.supports_long_cache_retention {
        body["prompt_cache_retention"] = Value::String("24h".to_string());
    }
    // Model + request samplingParams are deliberately last so configured keys win.
    let resolved_sampling = resolve_sampling_params(
        request.model_spec.as_ref(),
        request.thinking_level,
        &request.sampling_params,
    );
    if let Value::Object(body) = &mut body {
        for (name, value) in resolved_sampling {
            body.insert(name, raw_value(&value)?);
        }
    }
    Ok(body)
}

#[cfg(test)]
pub(crate) fn affinity_headers(request: &ProviderRequest) -> BTreeMap<String, String> {
    affinity_headers_with_env(request, None)
}

pub(crate) fn affinity_headers_with_env(
    request: &ProviderRequest,
    env: Option<&Environment>,
) -> BTreeMap<String, String> {
    if resolve_cache_retention(request.cache_retention, env) == CacheRetention::None {
        return BTreeMap::new();
    }
    let compat = ResolvedOpenAiCompletionsCompat::for_request(request);
    let Some(session_id) = request
        .session_id
        .as_ref()
        .filter(|_| compat.send_session_affinity_headers)
    else {
        return BTreeMap::new();
    };
    match compat.session_affinity_format {
        SessionAffinityFormat::Openrouter => {
            BTreeMap::from([("x-session-id".to_string(), session_id.clone())])
        }
        SessionAffinityFormat::Openai => BTreeMap::from([
            ("session_id".to_string(), session_id.clone()),
            ("x-client-request-id".to_string(), session_id.clone()),
            ("x-session-affinity".to_string(), session_id.clone()),
        ]),
        SessionAffinityFormat::OpenaiNosession => BTreeMap::from([
            ("x-client-request-id".to_string(), session_id.clone()),
            ("x-session-affinity".to_string(), session_id.clone()),
        ]),
    }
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

fn short_hash(value: &str) -> String {
    let (mut a, mut b) = (0xdeadbeefu32, 0x41c6ce57u32);
    for c in value.encode_utf16() {
        a = (a ^ u32::from(c)).wrapping_mul(2654435761);
        b = (b ^ u32::from(c)).wrapping_mul(1597334677);
    }
    a = (a ^ (a >> 16)).wrapping_mul(2246822507) ^ (b ^ (b >> 13)).wrapping_mul(3266489909);
    b = (b ^ (b >> 16)).wrapping_mul(2246822507) ^ (a ^ (a >> 13)).wrapping_mul(3266489909);
    fn base36(mut n: u32) -> String {
        let mut v = Vec::new();
        loop {
            v.push(char::from_digit(n % 36, 36).unwrap());
            n /= 36;
            if n == 0 {
                break;
            }
        }
        v.into_iter().rev().collect()
    }
    format!("{}{}", base36(b), base36(a))
}

fn normalize_completions_tool_call_id(id: &str, provider: &str) -> String {
    if let Some((call_raw, item_raw)) = id.split_once('|') {
        let sanitize = |s: &str| -> String {
            s.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect()
        };
        let call_id = sanitize(call_raw);
        let item_id = sanitize(item_raw);
        let combined = if item_id.is_empty() {
            call_id.clone()
        } else {
            format!("{call_id}_{item_id}")
        };
        if combined.len() <= 40 {
            return combined;
        }
        let hash = short_hash(id);
        let hash8 = &hash[..hash.len().min(8)];
        let prefix_len = 40usize.saturating_sub(hash8.len() + 1).max(1);
        let prefix: String = call_id.chars().take(prefix_len).collect();
        return format!("{prefix}_{hash8}");
    }
    if provider == "openai" && id.len() > 40 {
        return id.chars().take(40).collect();
    }
    id.to_string()
}

fn find_last_non_additive_system_change(systems: &[&SystemMessage]) -> Option<usize> {
    let mut declared: HashSet<&str> = HashSet::new();
    let mut last = None;
    for (index, system) in systems.iter().enumerate() {
        if system
            .tools_removed
            .as_ref()
            .is_some_and(|removed| !removed.is_empty())
        {
            last = Some(index);
        }
        for tool in system.tools_added.iter().flatten() {
            if !declared.insert(tool.name.as_str()) {
                last = Some(index);
            }
        }
    }
    last
}

fn build_messages_and_tools(
    request: &ProviderRequest,
    compat: &ResolvedOpenAiCompletionsCompat,
) -> Result<(Vec<Value>, Vec<ToolSpec>), pi_plugin::ProviderError> {
    let provider_name = request
        .model_spec
        .as_ref()
        .map_or("openai", |spec| spec.provider.as_str());
    let target = TransformTarget::from_request(
        provider_name,
        "openai-completions",
        &request.model,
        request.model_spec.as_ref(),
    );
    let transformed = transform_messages(
        &request.messages,
        target,
        Some(|id: &str, _: &pi_core::AssistantMessage| {
            normalize_completions_tool_call_id(id, target.provider)
        }),
    );

    let legacy_deferred_tool_names = if compat.deferred_tools_mode == Some(DeferredToolsMode::Kimi)
    {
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

    let has_system_tool_deltas = transformed.iter().any(|message| {
        matches!(
            message,
            Message::System(system)
                if system.tools_added.as_ref().is_some_and(|v| !v.is_empty())
                    || system.tools_removed.as_ref().is_some_and(|v| !v.is_empty())
        )
    });
    let supports_mid_tool_additions =
        compat.supports_mid_convo_system_messages && compat.supports_mid_convo_tool_additions;
    let system_messages: Vec<&SystemMessage> = transformed
        .iter()
        .filter_map(|message| match message {
            Message::System(system) => Some(system),
            _ => None,
        })
        .collect();
    let leading_system = matches!(transformed.first(), Some(Message::System(_)));

    let (top_level_tools, folded_system_messages) = if has_system_tool_deltas {
        if supports_mid_tool_additions {
            let folded = std::cmp::max(
                usize::from(leading_system),
                find_last_non_additive_system_change(&system_messages).map_or(0, |index| index + 1),
            );
            let mut current: Vec<ToolSpec> = Vec::new();
            for system in system_messages.iter().take(folded) {
                for removed in system.tools_removed.iter().flatten() {
                    current.retain(|tool| tool.name != removed.name);
                }
                for added in system.tools_added.iter().flatten() {
                    if let Some(existing) = current.iter_mut().find(|tool| tool.name == added.name)
                    {
                        *existing = tool_spec_from_declaration(added);
                    } else {
                        current.push(tool_spec_from_declaration(added));
                    }
                }
            }
            (current, folded)
        } else {
            let current = SystemMessage::current_tools(&transformed)
                .into_iter()
                .map(|decl| tool_spec_from_declaration(&decl))
                .collect::<Vec<_>>();
            (current, system_messages.len())
        }
    } else {
        let filtered = request
            .tools
            .iter()
            .filter(|tool| !legacy_deferred_tool_names.contains(&tool.name))
            .cloned()
            .collect::<Vec<_>>();
        (filtered, system_messages.len())
    };

    let mut messages = Vec::new();
    let mut pending_tool_images = Vec::new();
    let mut last_was_tool_result = false;
    let instruction_role = if request
        .model_spec
        .as_ref()
        .is_some_and(|model| model.reasoning)
        && compat.supports_developer_role
    {
        "developer"
    } else {
        "system"
    };

    let leading_system_prompt = if compat.supports_mid_convo_system_messages {
        request.system_prompt.clone()
    } else {
        pi_core::SystemMessage::fold(&request.system_prompt, &request.messages)
    };
    if !leading_system_prompt.is_empty() {
        messages.push(json!({"role": instruction_role, "content": leading_system_prompt}));
    }

    let mut system_index = 0usize;
    for (position, message) in transformed.iter().enumerate() {
        if let Message::System(system) = message {
            let current_sys_idx = system_index;
            system_index += 1;
            if !compat.supports_mid_convo_system_messages {
                // Instructions were folded above; they must not split a tool batch.
                continue;
            }
            let had_tool_images = !pending_tool_images.is_empty();
            flush_tool_images(
                &mut messages,
                &mut pending_tool_images,
                compat.requires_assistant_after_tool_result,
            );
            if had_tool_images {
                last_was_tool_result = false;
            }
            if supports_mid_tool_additions
                && current_sys_idx >= folded_system_messages
                && let Some(added) = system.tools_added.as_ref().filter(|v| !v.is_empty())
            {
                let tools_json = added
                    .iter()
                    .map(|decl| tool_value(&tool_spec_from_declaration(decl), compat))
                    .collect::<Result<Vec<_>, _>>()?;
                if !tools_json.is_empty() {
                    messages.push(json!({"role": "system", "tools": tools_json}));
                }
            }
            let text = if position == 0 && request.system_prompt.is_empty() {
                system.render()
            } else {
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
            };
            if !text.is_empty() {
                messages.push(json!({"role": instruction_role, "content": text}));
            }
            continue;
        }
        if !matches!(message, Message::ToolResult(_)) {
            let had_tool_images = !pending_tool_images.is_empty();
            flush_tool_images(
                &mut messages,
                &mut pending_tool_images,
                compat.requires_assistant_after_tool_result,
            );
            if had_tool_images {
                last_was_tool_result = false;
            }
        }
        match message {
            Message::System(_) => continue,
            Message::User(message) => {
                if last_was_tool_result && compat.requires_assistant_after_tool_result {
                    messages.push(assistant_tool_bridge());
                }
                messages.push(json!({
                    "role": "user", "content": user_content(&message.content)
                }));
                last_was_tool_result = false;
            }
            Message::Custom(message) => {
                if last_was_tool_result && compat.requires_assistant_after_tool_result {
                    messages.push(assistant_tool_bridge());
                }
                messages.push(json!({
                    "role": "user", "content": user_content(&message.content.clone().into_blocks())
                }));
                last_was_tool_result = false;
            }
            Message::Assistant(message) => {
                if let Some(message) = assistant_message(message, request, compat)? {
                    messages.push(message);
                }
                last_was_tool_result = false;
            }
            Message::ToolResult(message) => {
                let text = blocks_text(&message.content);
                let has_images = message
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::Image(_)));
                let mut value = json!({
                    "role": "tool", "tool_call_id": message.tool_call_id.as_str(),
                    "content": if text.is_empty() {
                        if has_images { "(see attached image)" } else { "(no tool output)" }
                    } else { text.as_str() }
                });
                if compat.requires_tool_result_name && !message.tool_name.is_empty() {
                    value["name"] = Value::String(message.tool_name.clone());
                }
                messages.push(value);
                if target.supports_images {
                    pending_tool_images.extend(message.content.iter().filter_map(image_part));
                }
                if compat.deferred_tools_mode == Some(DeferredToolsMode::Kimi)
                    && let Some(names) = &message.added_tool_names
                {
                    let tools = request
                        .tools
                        .iter()
                        .filter(|tool| names.contains(&tool.name))
                        .map(|tool| tool_value(tool, compat))
                        .collect::<Result<Vec<_>, _>>()?;
                    if !tools.is_empty() {
                        messages.push(json!({"role": "system", "tools": tools}));
                    }
                }
                last_was_tool_result = true;
            }
        }
    }
    flush_tool_images(
        &mut messages,
        &mut pending_tool_images,
        compat.requires_assistant_after_tool_result,
    );
    Ok((messages, top_level_tools))
}

fn assistant_message(
    message: &pi_core::AssistantMessage,
    request: &ProviderRequest,
    compat: &ResolvedOpenAiCompletionsCompat,
) -> Result<Option<Value>, pi_plugin::ProviderError> {
    let grammar = pi_provider::grammar_tool_input_properties(
        &request.tools,
        compat.supports_open_ai_grammar_tools,
    )
    .map_err(pi_plugin::ProviderError::Protocol)?;
    let text = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) if !text.text.trim().is_empty() => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    let all_thinking: Vec<&pi_core::ThinkingContent> = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Thinking(thinking) => Some(thinking),
            _ => None,
        })
        .collect();
    let non_empty_thinking: Vec<&pi_core::ThinkingContent> = all_thinking
        .iter()
        .copied()
        .filter(|thinking| !thinking.thinking.trim().is_empty())
        .collect();
    let tool_call_blocks: Vec<&pi_core::ToolCall> = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolCall(call) => Some(call),
            _ => None,
        })
        .collect();
    let reasoning_replay = resolve_reasoning_replay(&all_thinking, &tool_call_blocks);
    let calls = tool_call_blocks.iter().map(|call| {
        if let Some(property) = grammar.get(&call.name) {
            let arguments = raw_value(&call.arguments)?;
            let input = arguments.get(property).and_then(Value::as_str).ok_or_else(|| pi_plugin::ProviderError::Protocol(format!("Grammar tool call \"{}\" requires argument \"{property}\" to be a string.", call.name)))?;
            Ok(json!({"id":call.id.as_str(),"type":"custom","custom":{"name":call.name,"input":input}}))
        } else {
            Ok(json!({"id":call.id.as_str(),"type":"function","function":{"name":call.name,"arguments":call.arguments.to_string()}}))
        }
    }).collect::<Result<Vec<_>, pi_plugin::ProviderError>>()?;
    let mut value = json!({
        "role": "assistant",
        "content": if compat.requires_assistant_after_tool_result
            || compat.requires_non_null_assistant_content
        {
            Value::String(String::new())
        } else {
            Value::Null
        }
    });
    let provider_id = request
        .model_spec
        .as_ref()
        .map_or("", |model| model.provider.as_str());
    if compat.requires_thinking_as_text && !non_empty_thinking.is_empty() {
        let thinking = non_empty_thinking
            .iter()
            .map(|block| block.thinking.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut parts = vec![json!({"type": "text", "text": thinking})];
        if !text.is_empty() {
            parts.push(json!({"type": "text", "text": text}));
        }
        value["content"] = Value::Array(parts);
    } else {
        if !text.is_empty() {
            value["content"] = Value::String(text);
        }
        if !non_empty_thinking.is_empty() {
            let replay_field = match &reasoning_replay {
                Some(CompletionsThinkingSignature::Field(field)) => Some(field.as_str()),
                Some(CompletionsThinkingSignature::Opaque {
                    field: Some(field), ..
                }) => Some(field.as_str()),
                _ => None,
            };
            if let Some(field) = replay_field {
                let wire_field = if provider_id == "opencode-go" && field == "reasoning" {
                    "reasoning_content"
                } else {
                    field
                };
                value[wire_field] = Value::String(
                    non_empty_thinking
                        .iter()
                        .map(|block| block.thinking.as_str())
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
        }
    }
    if !calls.is_empty() {
        value["tool_calls"] = Value::Array(calls);
    }
    match reasoning_replay {
        Some(CompletionsThinkingSignature::Details(details)) => {
            value["reasoning_details"] = Value::Array(details);
        }
        Some(CompletionsThinkingSignature::Opaque { opaque, .. }) => {
            value["reasoning_opaque"] = Value::String(opaque);
        }
        _ => {}
    }
    if compat.requires_reasoning_content_on_assistant_messages
        && request
            .model_spec
            .as_ref()
            .is_some_and(|model| model.reasoning)
        && value.get("reasoning_content").is_none()
    {
        value["reasoning_content"] = Value::String(String::new());
    }
    let has_content = value.get("content").is_some_and(|content| match content {
        Value::String(content) => !content.is_empty(),
        Value::Array(content) => !content.is_empty(),
        _ => false,
    });
    Ok((has_content || value.get("tool_calls").is_some()).then_some(value))
}

fn flush_tool_images(messages: &mut Vec<Value>, images: &mut Vec<Value>, requires_bridge: bool) {
    if images.is_empty() {
        return;
    }
    if requires_bridge {
        messages.push(assistant_tool_bridge());
    }
    let mut parts = vec![json!({
        "type":"text", "text":"Attached image(s) from tool result:"
    })];
    parts.append(images);
    messages.push(json!({"role":"user", "content":parts}));
}

fn assistant_tool_bridge() -> Value {
    json!({"role": "assistant", "content": "I have processed the tool results."})
}

fn tool_value(
    tool: &ToolSpec,
    compat: &ResolvedOpenAiCompletionsCompat,
) -> Result<Value, pi_plugin::ProviderError> {
    if let Some(grammar) =
        pi_provider::resolve_grammar_sampling(tool, compat.supports_open_ai_grammar_tools)
            .map_err(pi_plugin::ProviderError::Protocol)?
    {
        return Ok(
            json!({"type":"custom","custom":{"name":tool.name,"description":tool.description,"format":{"type":"grammar","grammar":{"syntax":grammar.format,"definition":grammar.definition}}}}),
        );
    }
    let strict = pi_provider::resolve_json_schema_sampling(tool, compat.supports_strict_mode)
        .map_err(pi_plugin::ProviderError::Protocol)?;
    let parameters = raw_value(&tool.parameters)?;
    let mut function = json!({"name":tool.name,"description":tool.description,"parameters":strict.as_ref().unwrap_or(&parameters)});
    if compat.supports_strict_mode {
        function["strict"] = Value::Bool(strict.is_some());
    }
    Ok(json!({"type":"function","function":function}))
}

fn raw_value(value: &serde_json::value::RawValue) -> Result<Value, pi_plugin::ProviderError> {
    serde_json::from_str(value.get())
        .map_err(|error| pi_plugin::ProviderError::Protocol(error.to_string()))
}

fn user_content(blocks: &[ContentBlock]) -> Value {
    if blocks
        .iter()
        .all(|block| matches!(block, ContentBlock::Text(_)))
    {
        return Value::String(blocks_text(blocks));
    }
    Value::Array(
        blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(value) => Some(json!({"type":"text","text":value.text})),
                ContentBlock::Image(_) => image_part(block),
                ContentBlock::Thinking(_) | ContentBlock::ToolCall(_) => None,
            })
            .collect(),
    )
}

fn image_part(block: &ContentBlock) -> Option<Value> {
    let ContentBlock::Image(image) = block else {
        return None;
    };
    Some(json!({
        "type":"image_url",
        "image_url":{"url":format!("data:{};base64,{}", image.mime_type, image.data)}
    }))
}

fn blocks_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(value) => Some(value.text.as_str()),
            ContentBlock::Thinking(value) => Some(value.thinking.as_str()),
            ContentBlock::Image(_) | ContentBlock::ToolCall(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn apply_thinking(
    request: &ProviderRequest,
    compat: &ResolvedOpenAiCompletionsCompat,
    thinking_budget: Option<u64>,
    body: &mut Value,
) {
    let Some(model) = request.model_spec.as_ref().filter(|model| model.reasoning) else {
        return;
    };
    let enabled = request.thinking_level != ThinkingLevel::Off;
    let mapped = mapped_effort(model, request.thinking_level);
    match compat.thinking_format {
        ThinkingFormat::Zai => {
            body["thinking"] = if enabled {
                json!({"type": "enabled", "clear_thinking": false})
            } else {
                json!({"type": "disabled"})
            };
            if enabled {
                add_reasoning_effort(body, mapped, compat);
            }
        }
        ThinkingFormat::Qwen => {
            body["enable_thinking"] = Value::Bool(enabled);
            if enabled {
                add_reasoning_effort(body, mapped, compat);
            }
        }
        ThinkingFormat::QwenChatTemplate => {
            body["chat_template_kwargs"] = json!({
                "enable_thinking": enabled,
                "preserve_thinking": true
            });
        }
        ThinkingFormat::ChatTemplate => {
            if let Some(values) = resolve_chat_template_values(
                &compat.chat_template_kwargs,
                enabled,
                mapped.as_deref(),
                thinking_budget,
            ) {
                body["chat_template_kwargs"] = Value::Object(values);
            }
        }
        ThinkingFormat::Baseten => {
            if let Some(values) = resolve_chat_template_values(
                &compat.chat_template_args,
                enabled,
                mapped.as_deref(),
                thinking_budget,
            ) {
                body["chat_template_args"] = Value::Object(values);
            }
            add_reasoning_effort(body, mapped, compat);
        }
        ThinkingFormat::Deepseek | ThinkingFormat::AntLing => {
            if enabled {
                body["thinking"] = json!({"type": "enabled"});
            } else if model.thinking_level_map.get("off") != Some(&None) {
                body["thinking"] = json!({"type": "disabled"});
            }
            if enabled {
                add_reasoning_effort(body, mapped, compat);
            }
        }
        ThinkingFormat::Openrouter => {
            if let Some(effort) = mapped {
                body["reasoning"] = json!({"effort": effort});
            } else if !enabled && model.thinking_level_map.get("off") != Some(&None) {
                body["reasoning"] = json!({"effort": "none"});
            }
        }
        ThinkingFormat::Together => {
            body["reasoning"] = json!({"enabled": enabled});
            if enabled {
                add_reasoning_effort(body, mapped, compat);
            }
        }
        ThinkingFormat::StringThinking => {
            if let Some(effort) = mapped {
                body["thinking"] = Value::String(effort);
            } else if !enabled && model.thinking_level_map.get("off") != Some(&None) {
                body["thinking"] = Value::String("none".to_string());
            }
        }
        ThinkingFormat::Openai => add_reasoning_effort(body, mapped, compat),
    }
}

fn add_reasoning_effort(
    body: &mut Value,
    effort: Option<String>,
    compat: &ResolvedOpenAiCompletionsCompat,
) {
    if compat.supports_reasoning_effort
        && let Some(effort) = effort
    {
        body["reasoning_effort"] = Value::String(effort);
    }
}

fn mapped_effort(model: &ModelSpec, level: ThinkingLevel) -> Option<String> {
    match model.thinking_level_map.get(level.as_str()) {
        Some(Some(value)) => Some(value.clone()),
        Some(None) => None,
        None if level != ThinkingLevel::Off => Some(level.as_str().to_string()),
        None => None,
    }
}

fn resolve_chat_template_values(
    configured: &BTreeMap<String, Value>,
    enabled: bool,
    effort: Option<&str>,
    thinking_budget: Option<u64>,
) -> Option<serde_json::Map<String, Value>> {
    let mut values = serde_json::Map::new();
    for (name, value) in configured {
        let resolved = match value {
            Value::Object(variable) => {
                if !enabled
                    && variable
                        .get("omitWhenOff")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                {
                    continue;
                }
                match variable.get("$var").and_then(Value::as_str) {
                    Some("thinking.enabled") => Value::Bool(enabled),
                    Some("thinking.effort") => {
                        let Some(effort) = effort else { continue };
                        Value::String(effort.to_string())
                    }
                    Some("thinking.budget") => {
                        let Some(thinking_budget) = thinking_budget else {
                            continue;
                        };
                        Value::from(thinking_budget)
                    }
                    _ => value.clone(),
                }
            }
            _ => value.clone(),
        };
        values.insert(name.clone(), resolved);
    }
    (!values.is_empty()).then_some(values)
}

impl ThinkingTokenBudgetField {
    fn as_str(self) -> &'static str {
        match self {
            Self::TokenBudget => "thinking_token_budget",
            Self::Budget => "thinking_budget",
            Self::BudgetTokens => "thinking_budget_tokens",
        }
    }
}

fn thinking_budget(request: &ProviderRequest) -> Option<u64> {
    if request.thinking_level == ThinkingLevel::Off
        || !request
            .model_spec
            .as_ref()
            .is_some_and(|model| model.reasoning)
    {
        return None;
    }
    let budget: u64 = request
        .thinking_budgets
        .and_then(|budgets| budgets.for_level(request.thinking_level))
        .unwrap_or(match request.thinking_level {
            ThinkingLevel::Minimal => 1_024,
            ThinkingLevel::Low => 2_048,
            ThinkingLevel::Medium => 8_192,
            ThinkingLevel::High | ThinkingLevel::XHigh | ThinkingLevel::Max => 16_384,
            ThinkingLevel::Off => 0,
        });
    let ceiling = request
        .max_output_tokens
        .or_else(|| request.model_spec.as_ref().map(|model| model.max_tokens))?;
    let clamped = budget.min(ceiling.saturating_sub(1_024));
    (clamped > 0).then_some(clamped)
}

fn has_tool_history(messages: &[Message]) -> bool {
    messages.iter().any(|message| match message {
        Message::Assistant(message) => message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolCall(_))),
        Message::ToolResult(_) => true,
        Message::System(_) | Message::User(_) | Message::Custom(_) => false,
    })
}

fn apply_anthropic_cache_control(
    messages: &mut [Value],
    tools: &mut [Value],
    cache_control: &Value,
) {
    if let Some(message) = messages.iter_mut().find(|message| {
        matches!(
            message.get("role").and_then(Value::as_str),
            Some("system" | "developer")
        )
    }) {
        add_cache_control_to_content(message, cache_control);
    }
    if let Some(tool) = tools.last_mut() {
        tool["cache_control"] = cache_control.clone();
    }
    for message in messages.iter_mut().rev() {
        if matches!(
            message.get("role").and_then(Value::as_str),
            Some("user" | "assistant" | "tool")
        ) && add_cache_control_to_content(message, cache_control)
        {
            break;
        }
    }
}

fn add_cache_control_to_content(message: &mut Value, cache_control: &Value) -> bool {
    let Some(content) = message.get_mut("content") else {
        return false;
    };
    if let Some(text) = content.as_str().filter(|text| !text.is_empty()) {
        *content = json!([{
            "type": "text",
            "text": text,
            "cache_control": cache_control
        }]);
        return true;
    }
    if let Some(parts) = content.as_array_mut()
        && let Some(text) = parts
            .iter_mut()
            .rev()
            .find(|part| part.get("type").and_then(Value::as_str) == Some("text"))
    {
        text["cache_control"] = cache_control.clone();
        return true;
    }
    false
}

fn detect_compat(model: Option<&ModelSpec>) -> ResolvedOpenAiCompletionsCompat {
    let provider = model.map_or("", |model| model.provider.as_str());
    let base_url = model
        .and_then(|model| model.base_url.as_deref())
        .unwrap_or_default();
    let id = model.map_or("", |model| model.id.as_str());
    let is_zai = matches!(provider, "zai" | "zai-coding-cn")
        || base_url.contains("api.z.ai")
        || base_url.contains("open.bigmodel.cn");
    let is_together = provider == "together"
        || base_url.contains("api.together.ai")
        || base_url.contains("api.together.xyz");
    let is_moonshot =
        matches!(provider, "moonshotai" | "moonshotai-cn") || base_url.contains("api.moonshot.");
    let is_openrouter = provider == "openrouter" || base_url.contains("openrouter.ai");
    let is_cloudflare_workers =
        provider == "cloudflare-workers-ai" || base_url.contains("api.cloudflare.com");
    let is_cloudflare_gateway =
        provider == "cloudflare-ai-gateway" || base_url.contains("gateway.ai.cloudflare.com");
    let is_nvidia = provider == "nvidia" || base_url.contains("integrate.api.nvidia.com");
    let is_ant_ling = provider == "ant-ling" || base_url.contains("api.ant-ling.com");
    let is_deepseek =
        provider == "deepseek" || base_url.to_ascii_lowercase().contains("deepseek.com");
    let is_non_standard = is_nvidia
        || provider == "cerebras"
        || base_url.contains("cerebras.ai")
        || provider == "xai"
        || base_url.contains("api.x.ai")
        || is_together
        || base_url.contains("chutes.ai")
        || is_deepseek
        || is_zai
        || is_moonshot
        || provider == "opencode"
        || base_url.contains("opencode.ai")
        || is_cloudflare_workers
        || is_cloudflare_gateway
        || is_ant_ling;
    let use_max_tokens = base_url.contains("chutes.ai")
        || is_deepseek
        || is_moonshot
        || is_cloudflare_gateway
        || is_together
        || is_nvidia
        || is_ant_ling
        || is_zai;
    let is_grok = provider == "xai" || base_url.contains("api.x.ai");
    // Only OpenAI's own API defaults to the developer role (#10741).
    let is_openai = provider == "openai" || base_url.contains("api.openai.com");
    ResolvedOpenAiCompletionsCompat {
        supports_store: !is_non_standard,
        supports_developer_role: is_openai,
        supports_reasoning_effort: !(is_grok
            || is_zai
            || is_moonshot
            || is_together
            || is_cloudflare_gateway
            || is_nvidia
            || is_ant_ling),
        supports_usage_in_streaming: true,
        supports_finish_reason: true,
        max_tokens_field: if use_max_tokens {
            MaxTokensField::MaxTokens
        } else {
            MaxTokensField::MaxCompletionTokens
        },
        requires_tool_result_name: false,
        requires_assistant_after_tool_result: false,
        requires_non_null_assistant_content: false,
        requires_tools_with_tool_history: false,
        requires_thinking_as_text: false,
        requires_reasoning_content_on_assistant_messages: is_deepseek,
        thinking_format: if is_deepseek || is_ant_ling {
            ThinkingFormat::Deepseek
        } else if is_zai {
            ThinkingFormat::Zai
        } else if is_together {
            ThinkingFormat::Together
        } else if is_openrouter {
            ThinkingFormat::Openrouter
        } else {
            ThinkingFormat::Openai
        },
        chat_template_kwargs: BTreeMap::new(),
        chat_template_args: BTreeMap::new(),
        cache_control_format: (provider == "openrouter" && id.starts_with("anthropic/"))
            .then_some(CacheControlFormat::Anthropic),
        open_router_routing: None,
        vercel_gateway_routing: None,
        zai_tool_stream: false,
        supports_thinking_token_budget: false,
        thinking_token_budget_field: None,
        supports_open_ai_grammar_tools: false,
        supports_strict_mode: false,
        send_session_affinity_headers: is_openrouter,
        deferred_tools_mode: None,
        session_affinity_format: if is_openrouter {
            SessionAffinityFormat::Openrouter
        } else {
            SessionAffinityFormat::Openai
        },
        supports_long_cache_retention: !(is_together
            || is_cloudflare_workers
            || is_cloudflare_gateway
            || is_nvidia
            || is_ant_ling),
        prompt_cache_key_mode: PromptCacheKeyMode::Auto,
        vllm_priority: None,
        supports_mid_convo_system_messages: false,
        supports_mid_convo_tool_additions: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_core::{
        ImageContent, ModelId, TextContent, ToolCallId, ToolExecutionMode, ToolResultMessage,
        Usage, UserMessage,
    };
    use std::sync::Arc;

    fn raw(value: Value) -> Arc<serde_json::value::RawValue> {
        pi_core::json::parse_raw_value(&serde_json::to_vec(&value).unwrap()).unwrap()
    }

    #[test]
    fn grammar_and_strict_tool_projection_follow_explicit_capabilities() {
        let mut tool = ToolSpec {
            name: "execute".into(),
            label: "Execute".into(),
            description: "Execute source".into(),
            parameters: raw(
                json!({"type":"object","properties":{"source":{"type":"string"}},"required":["source"]}),
            ),
            output_schema: None,
            constrained_sampling: Some(pi_core::ConstrainedSampling::Grammar {
                variants: BTreeMap::from([(pi_core::GrammarFormat::OpenAiRegex, ".*".into())]),
            }),
            execution_mode: ToolExecutionMode::Parallel,
            prompt_snippet: None,
            prompt_guidelines: vec![],
        };
        let mut compat = detect_compat(None);
        assert_eq!(tool_value(&tool, &compat).unwrap()["type"], "function");
        compat.supports_open_ai_grammar_tools = true;
        let custom = tool_value(&tool, &compat).unwrap();
        assert_eq!(
            custom["custom"]["format"]["grammar"],
            json!({"syntax":"regex","definition":".*"})
        );
        tool.constrained_sampling = Some(pi_core::ConstrainedSampling::JsonSchema {
            strict: pi_core::ToolSchemaStrict::Require,
        });
        assert!(tool_value(&tool, &compat).is_err());
        compat.supports_strict_mode = true;
        let strict = tool_value(&tool, &compat).unwrap();
        assert_eq!(strict["function"]["strict"], true);
        assert_eq!(
            strict["function"]["parameters"]["additionalProperties"],
            false
        );
    }

    #[test]
    fn converts_user_image_to_data_url() {
        let request = ProviderRequest {
            model: ModelId::new("gpt"),
            model_spec: None,
            system_prompt: String::new(),
            tools: vec![],
            thinking_level: pi_core::ThinkingLevel::Off,
            thinking_budgets: None,
            max_output_tokens: Some(123),
            cache_retention: None,
            headers: Default::default(),
            sampling_params: std::collections::BTreeMap::from([(
                "temperature".to_string(),
                raw(json!(0.4)),
            )]),
            session_id: None,
            messages: vec![Message::User(pi_core::UserMessage {
                content: vec![
                    ContentBlock::Text(pi_core::TextContent::new("look")),
                    ContentBlock::Image(ImageContent {
                        data: "YWJj".to_string(),
                        mime_type: "image/png".to_string(),
                    }),
                ],
                timestamp_ms: 0,
            })],
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let body = request_body(&request).unwrap();
        assert_eq!(body["max_completion_tokens"], 123);
        assert_eq!(body["temperature"], 0.4);
        assert_eq!(body["messages"][0]["content"][1]["type"], "image_url");
        assert_eq!(
            body["messages"][0]["content"][1]["image_url"]["url"],
            "data:image/png;base64,YWJj"
        );
    }

    #[test]
    fn defers_tool_images_until_every_result_in_the_batch_is_serialized() {
        let request = ProviderRequest {
            model: ModelId::new("gpt"),
            model_spec: None,
            system_prompt: String::new(),
            tools: vec![],
            thinking_level: pi_core::ThinkingLevel::Off,
            thinking_budgets: None,
            max_output_tokens: None,
            cache_retention: None,
            headers: Default::default(),
            sampling_params: Default::default(),
            session_id: None,
            messages: vec![
                Message::ToolResult(Arc::new(ToolResultMessage {
                    duration_ms: None,
                    tool_call_id: ToolCallId::new("image"),
                    tool_name: "read".to_string(),
                    content: vec![ContentBlock::Image(ImageContent {
                        data: "YWJj".to_string(),
                        mime_type: "image/png".to_string(),
                    })],
                    details: None,
                    usage: Some(Usage::default()),
                    added_tool_names: None,
                    is_error: false,
                    timestamp_ms: 0,
                })),
                Message::System(pi_core::SystemMessage::text("", 0)),
                Message::ToolResult(Arc::new(ToolResultMessage {
                    duration_ms: None,
                    tool_call_id: ToolCallId::new("text"),
                    tool_name: "bash".to_string(),
                    content: vec![ContentBlock::Text(TextContent::new("passed"))],
                    details: None,
                    usage: Some(Usage::default()),
                    added_tool_names: None,
                    is_error: false,
                    timestamp_ms: 0,
                })),
            ],
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let body = request_body(&request).unwrap();
        assert_eq!(body["messages"][0]["role"], "tool");
        assert_eq!(body["messages"][1]["role"], "tool");
        assert_eq!(body["messages"][2]["role"], "user");
        assert_eq!(body["messages"][2]["content"][1]["type"], "image_url");
    }

    #[test]
    fn models_json_compat_controls_chat_request_shape() {
        let mut model = ModelSpec::new(
            "custom",
            "reasoning-model",
            "Reasoning Model",
            "openai-completions",
        );
        model.reasoning = true;
        model
            .thinking_level_map
            .insert("high".to_string(), Some("provider-high".to_string()));
        model.compat = Some(raw(json!({
            "supportsStore": false,
            "supportsDeveloperRole": false,
            "supportsReasoningEffort": false,
            "supportsUsageInStreaming": false,
            "maxTokensField": "max_tokens",
            "requiresToolResultName": true,
            "requiresAssistantAfterToolResult": true,
            "thinkingFormat": "qwen",
            "openRouterRouting": {"only": ["test"]},
            "vercelGatewayRouting": {"order": ["test"]},
            "zaiToolStream": true,
            "thinkingTokenBudgetField": "thinking_budget_tokens",
            "supportsStrictMode": false,
            "sendSessionAffinityHeaders": true,
            "sessionAffinityFormat": "openai-nosession"
        })));
        let request = ProviderRequest {
            model: ModelId::new("reasoning-model"),
            model_spec: Some(model),
            system_prompt: "system".to_string(),
            messages: vec![
                Message::ToolResult(Arc::new(ToolResultMessage {
                    duration_ms: None,
                    tool_call_id: ToolCallId::new("call"),
                    tool_name: "lookup".to_string(),
                    content: vec![ContentBlock::Text(TextContent::new("result"))],
                    details: None,
                    usage: None,
                    added_tool_names: None,
                    is_error: false,
                    timestamp_ms: 0,
                })),
                Message::User(UserMessage::text("continue", 0)),
            ],
            tools: vec![ToolSpec {
                output_schema: None,
                constrained_sampling: None,
                name: "lookup".to_string(),
                label: "Lookup".to_string(),
                description: "lookup".to_string(),
                parameters: raw(json!({"type": "object"})),
                execution_mode: ToolExecutionMode::Parallel,
                prompt_snippet: None,
                prompt_guidelines: Vec::new(),
            }],
            thinking_level: ThinkingLevel::High,
            thinking_budgets: None,
            max_output_tokens: Some(4_096),
            cache_retention: None,
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: Some("session-1".to_string()),
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let body = request_body(&request).unwrap();
        let headers = affinity_headers(&request);

        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["name"], "lookup");
        assert_eq!(body["messages"][2]["role"], "assistant");
        assert_eq!(body["messages"][3]["role"], "user");
        assert!(body.get("stream_options").is_none());
        assert!(body.get("store").is_none());
        assert_eq!(body["max_tokens"], 4_096);
        assert!(body.get("max_completion_tokens").is_none());
        assert_eq!(body["enable_thinking"], true);
        assert_eq!(body["thinking_budget_tokens"], 3_072);
        assert_eq!(body["tool_stream"], true);
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["provider"]["only"][0], "test");
        assert_eq!(body["providerOptions"]["gateway"]["order"][0], "test");
        assert!(body["tools"][0]["function"].get("strict").is_none());
        assert_eq!(headers["x-client-request-id"], "session-1");
        assert_eq!(headers["x-session-affinity"], "session-1");
        assert!(!headers.contains_key("session_id"));
    }

    #[test]
    fn chat_template_compat_resolves_pi_thinking_variables() {
        let mut model = ModelSpec::new(
            "custom",
            "template-model",
            "Template Model",
            "openai-completions",
        );
        model.reasoning = true;
        model.compat = Some(raw(json!({
            "thinkingFormat": "chat-template",
            "chatTemplateKwargs": {
                "enable_thinking": {"$var": "thinking.enabled"},
                "effort": {"$var": "thinking.effort"},
                "budget": {"$var": "thinking.budget"},
                "literal": 7
            }
        })));
        let request = ProviderRequest {
            model: ModelId::new("template-model"),
            model_spec: Some(model),
            system_prompt: String::new(),
            messages: Vec::new(),
            tools: Vec::new(),
            thinking_level: ThinkingLevel::Medium,
            thinking_budgets: Some(pi_core::ThinkingBudgets {
                medium: Some(3_072),
                ..pi_core::ThinkingBudgets::default()
            }),
            max_output_tokens: None,
            cache_retention: None,
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: None,
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let body = request_body(&request).unwrap();

        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], true);
        assert_eq!(body["chat_template_kwargs"]["effort"], "medium");
        assert_eq!(body["chat_template_kwargs"]["budget"], 3_072);
        assert_eq!(body["chat_template_kwargs"]["literal"], 7);
    }

    #[test]
    fn completions_compat_defaults_developer_role_to_openai_and_fixes_ant_ling_zai_and_openrouter()
    {
        let mut custom = ModelSpec::new("ollama", "qwen3", "Qwen3", "openai-completions");
        custom.base_url = Some("http://localhost:11434/v1".into());
        custom.reasoning = true;
        let custom_compat = detect_compat(Some(&custom));
        assert!(!custom_compat.supports_developer_role);
        assert!(!custom_compat.requires_tools_with_tool_history);
        assert!(!custom_compat.send_session_affinity_headers);

        let mut openai = ModelSpec::new("openai", "o3", "o3", "openai-completions");
        openai.base_url = Some("https://api.openai.com/v1".into());
        openai.reasoning = true;
        assert!(detect_compat(Some(&openai)).supports_developer_role);

        let mut openrouter = ModelSpec::new(
            "openrouter",
            "anthropic/claude-sonnet-4",
            "Claude",
            "openai-completions",
        );
        openrouter.base_url = Some("https://openrouter.ai/api/v1".into());
        let or_compat = detect_compat(Some(&openrouter));
        assert!(or_compat.send_session_affinity_headers);
        assert_eq!(
            or_compat.session_affinity_format,
            SessionAffinityFormat::Openrouter
        );

        let mut zai = ModelSpec::new("zai", "glm-5", "GLM-5", "openai-completions");
        zai.reasoning = true;
        zai.thinking_level_map.insert("off".into(), None);
        let zai_req = ProviderRequest {
            model: zai.id.clone(),
            model_spec: Some(zai),
            system_prompt: String::new(),
            messages: vec![],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            thinking_budgets: None,
            max_output_tokens: None,
            cache_retention: None,
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: None,
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let zai_body = request_body(&zai_req).unwrap();
        assert_eq!(zai_body["thinking"], json!({"type": "disabled"}));

        let mut ant = ModelSpec::new("ant-ling", "ling-1", "Ling", "openai-completions");
        ant.reasoning = true;
        let ant_req = ProviderRequest {
            model: ant.id.clone(),
            model_spec: Some(ant),
            system_prompt: String::new(),
            messages: vec![],
            tools: vec![],
            thinking_level: ThinkingLevel::High,
            thinking_budgets: None,
            max_output_tokens: None,
            cache_retention: None,
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: None,
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let ant_body = request_body(&ant_req).unwrap();
        assert_eq!(ant_body["thinking"], json!({"type": "enabled"}));
    }

    #[test]
    fn completions_transforms_foreign_tool_ids_and_replays_three_reasoning_signature_kinds() {
        let mut model = ModelSpec::new("openrouter", "deepseek/r1", "R1", "openai-completions");
        model.base_url = Some("https://openrouter.ai/api/v1".into());
        model.reasoning = true;

        let foreign: Message = serde_json::from_value(json!({
            "role": "assistant",
            "content": [
                {"type": "thinking", "thinking": "foreign", "thinkingSignature": "arbitrary_bad_key"},
                {"type": "toolCall", "id": format!("call_abc|fc_{}", "x".repeat(80)), "name": "read", "arguments": {}}
            ],
            "provider": "openai",
            "api": "openai-responses",
            "model": "gpt-6.2-sol",
            "usage": Usage::default(),
            "stopReason": "toolUse",
            "timestamp": 1
        }))
        .unwrap();
        let details_sig =
            json!([{"type": "reasoning.encrypted", "data": "enc_blob", "id": "r1"}]).to_string();
        let same_details: Message = serde_json::from_value(json!({
            "role": "assistant",
            "content": [
                {"type": "thinking", "thinking": "step", "thinkingSignature": details_sig},
                {"type": "text", "text": "done"}
            ],
            "provider": "openrouter",
            "api": "openai-completions",
            "model": "deepseek/r1",
            "usage": Usage::default(),
            "stopReason": "stop",
            "timestamp": 3
        }))
        .unwrap();
        let same_bad_sig: Message = serde_json::from_value(json!({
            "role": "assistant",
            "content": [
                {"type": "thinking", "thinking": "step", "thinkingSignature": "not_an_allowed_field"},
                {"type": "text", "text": "ok"}
            ],
            "provider": "openrouter",
            "api": "openai-completions",
            "model": "deepseek/r1",
            "usage": Usage::default(),
            "stopReason": "stop",
            "timestamp": 4
        }))
        .unwrap();

        let req = ProviderRequest {
            model: model.id.clone(),
            model_spec: Some(model),
            system_prompt: String::new(),
            messages: vec![
                Message::User(UserMessage::text("go", 0)),
                foreign,
                Message::User(UserMessage::text("next", 2)),
                same_details,
                same_bad_sig,
            ],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            thinking_budgets: None,
            max_output_tokens: None,
            cache_retention: None,
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: None,
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let body = request_body(&req).unwrap();
        // requiresToolsWithToolHistory defaults false, so no empty tools array is emitted.
        assert!(body.get("tools").is_none());
        let msgs = body["messages"].as_array().unwrap();
        // Foreign tool call ID normalized to <= 40 chars without '|', and synthetic tool result added.
        let tc_id = msgs[1]["tool_calls"][0]["id"].as_str().unwrap();
        assert!(tc_id.len() <= 40 && !tc_id.contains('|'));
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[2]["tool_call_id"], tc_id);
        // reasoning_details replayed cleanly as array
        assert_eq!(msgs[4]["reasoning_details"][0]["data"], "enc_blob");
        // Unvalidated signature string is NOT injected as an arbitrary JSON key
        assert!(msgs[5].get("not_an_allowed_field").is_none());
    }
}
