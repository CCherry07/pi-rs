#![forbid(unsafe_code)]

//! Shared OpenAI Responses wire projection and SSE stream adaptation.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use async_stream::stream;
use async_trait::async_trait;
use futures::StreamExt;
use pi_core::{
    AbortSignal, Message, ModelSpec, ProviderId, ResponseMetadata, StreamEvent, SystemMessage,
    ToolDeclaration, ToolSpec, Usage,
};
use pi_plugin::{
    CacheRetention, Provider, ProviderAvailability, ProviderCallContext, ProviderError,
    ProviderRequest, ProviderStream,
};
use pi_provider::{
    HttpBodyStream, HttpTransport, ReqwestTransport, SseDecoder, TransportError,
    clamp_prompt_cache_key, insert_header, post_json_with_provider_hooks, read_error_response,
    resolve_cache_retention, resolve_sampling_params,
};
use pi_utils::time::unix_timestamp_ms as now_ms;
use serde::Deserialize;
use serde_json::{Value, json};

mod raw_payload_adapter {
    use std::sync::Arc;

    use pi_core::json::parse_raw_value;
    use pi_plugin::ProviderError;
    use serde_json::value::RawValue;

    pub(super) fn build_request(encoded: Vec<u8>) -> Result<Arc<RawValue>, ProviderError> {
        parse_raw_value(&encoded).map_err(|error| ProviderError::Protocol(error.to_string()))
    }
}

use crate::config::{OpenAiCompatibleConfig, validate_config};
use crate::request::SessionAffinityFormat;

mod replay;
mod state;

pub const OPENAI_RESPONSES_API: &str = "openai-responses";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptCacheKeyMode {
    #[default]
    Auto,
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OpenAiResponsesCompat {
    pub supports_developer_role: Option<bool>,
    pub session_affinity_format: Option<SessionAffinityFormat>,
    pub supports_long_cache_retention: Option<bool>,
    pub supports_strict_mode: Option<bool>,
    #[serde(rename = "supportsOpenAIGrammarTools")]
    pub supports_open_ai_grammar_tools: Option<bool>,
    pub supports_additional_tools: Option<bool>,
    pub supports_tool_search: Option<bool>,
    pub supports_explicit_prompt_cache_mode: Option<bool>,
    pub supports_mid_convo_effort: Option<bool>,
    pub supports_mid_convo_system_messages: Option<bool>,
    pub supports_max_output_tokens: Option<bool>,
    pub prompt_cache_key_mode: Option<PromptCacheKeyMode>,
}

#[derive(Debug, Clone)]
struct ResolvedOpenAiResponsesCompat {
    supports_developer_role: bool,
    session_affinity_format: SessionAffinityFormat,
    supports_long_cache_retention: bool,
    supports_strict_mode: bool,
    default_strict_null: bool,
    supports_open_ai_grammar_tools: bool,
    supports_additional_tools: bool,
    supports_tool_search: bool,
    supports_explicit_prompt_cache_mode: bool,
    supports_mid_convo_effort: bool,
    supports_mid_convo_system_messages: bool,
    supports_max_output_tokens: bool,
    prompt_cache_key_mode: PromptCacheKeyMode,
}

impl ResolvedOpenAiResponsesCompat {
    fn for_codex_request(request: &ProviderRequest) -> Self {
        let mut compat = Self::for_request(request);
        compat.supports_strict_mode = request
            .model_spec
            .as_ref()
            .and_then(|model| model.compat.as_ref())
            .and_then(|config| serde_json::from_str::<Value>(config.get()).ok())
            .and_then(|config| config["supportsStrictMode"].as_bool())
            .unwrap_or(true);
        compat.default_strict_null = true;
        compat
    }

    fn for_azure_request(request: &ProviderRequest) -> Self {
        let mut compat = Self::for_request(request);
        compat.supports_strict_mode = request
            .model_spec
            .as_ref()
            .and_then(|model| model.compat.as_ref())
            .and_then(|config| serde_json::from_str::<Value>(config.get()).ok())
            .and_then(|config| config["supportsStrictMode"].as_bool())
            .unwrap_or(true);
        compat
    }

    fn for_request(request: &ProviderRequest) -> Self {
        let configured = request
            .model_spec
            .as_ref()
            .and_then(|model| model.compat.clone())
            .and_then(|value| serde_json::from_str::<OpenAiResponsesCompat>(value.get()).ok())
            .unwrap_or_default();
        let openrouter = request.model_spec.as_ref().is_some_and(|model| {
            model.provider.as_str() == "openrouter"
                || model
                    .base_url
                    .as_deref()
                    .is_some_and(|url| url.contains("openrouter.ai"))
        });
        Self {
            supports_developer_role: configured.supports_developer_role.unwrap_or(true),
            session_affinity_format: configured.session_affinity_format.unwrap_or(if openrouter {
                SessionAffinityFormat::Openrouter
            } else {
                SessionAffinityFormat::Openai
            }),
            supports_long_cache_retention: configured.supports_long_cache_retention.unwrap_or(true),
            supports_strict_mode: configured.supports_strict_mode.unwrap_or(false),
            default_strict_null: false,
            supports_open_ai_grammar_tools: configured
                .supports_open_ai_grammar_tools
                .unwrap_or(false),
            supports_additional_tools: configured.supports_additional_tools.unwrap_or(false),
            supports_tool_search: configured.supports_tool_search.unwrap_or(false),
            supports_explicit_prompt_cache_mode: configured
                .supports_explicit_prompt_cache_mode
                .unwrap_or(false),
            supports_mid_convo_effort: configured.supports_mid_convo_effort.unwrap_or(false),
            supports_mid_convo_system_messages: configured
                .supports_mid_convo_system_messages
                .unwrap_or(false),
            supports_max_output_tokens: configured.supports_max_output_tokens.unwrap_or(true),
            prompt_cache_key_mode: configured.prompt_cache_key_mode.unwrap_or_default(),
        }
    }
}

/// Configurable provider for OpenAI Responses-compatible endpoints.
pub struct OpenAiResponsesCompatibleProvider {
    config: OpenAiCompatibleConfig,
    transport: Arc<dyn HttpTransport>,
}

impl OpenAiResponsesCompatibleProvider {
    pub fn new(config: OpenAiCompatibleConfig) -> Result<Self, ProviderError> {
        Self::with_transport(config, Arc::new(ReqwestTransport::new()))
    }

    pub fn with_transport(
        config: OpenAiCompatibleConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        validate_config(&config)?;
        Ok(Self { config, transport })
    }

    pub(crate) fn endpoint(&self) -> String {
        responses_endpoint(&self.config.base_url)
    }

    fn headers(
        &self,
        request: &ProviderRequest,
        cache_retention: CacheRetention,
    ) -> BTreeMap<String, String> {
        let mut headers = self.config.headers.clone();
        insert_header(&mut headers, "Accept", "text/event-stream");
        insert_header(&mut headers, "Content-Type", "application/json");
        if let Some(key) = &self.config.api_key {
            insert_header(&mut headers, "Authorization", format!("Bearer {key}"));
        }
        for (name, value) in response_affinity_headers(request, cache_retention) {
            insert_header(&mut headers, name, value);
        }
        // Match Codex client thread identity without a provider-specific switch.
        // Unlike cache affinity, this stays present when prompt caching is off.
        if let Some(session_id) = request
            .session_id
            .as_ref()
            .filter(|id| !id.trim().is_empty())
        {
            insert_header(&mut headers, "thread-id", session_id.clone());
        }
        for (name, value) in &request.headers {
            insert_header(&mut headers, name, value);
        }
        headers
    }
}

#[async_trait]
impl Provider for OpenAiResponsesCompatibleProvider {
    fn id(&self) -> ProviderId {
        self.config.provider_id.clone()
    }

    fn availability(&self) -> ProviderAvailability {
        if self.config.api_key.is_some() {
            ProviderAvailability::Available
        } else {
            ProviderAvailability::MissingCredentials
        }
    }

    async fn stream(
        &self,
        request: ProviderRequest,
        context: ProviderCallContext,
        signal: AbortSignal,
    ) -> Result<ProviderStream, ProviderError> {
        let cache_retention = resolve_cache_retention(request.cache_retention, Some(context.env()));
        let headers = self.headers(&request, cache_retention);
        let endpoint = request
            .model_spec
            .as_ref()
            .and_then(|model| model.base_url.as_deref())
            .map(responses_endpoint)
            .unwrap_or_else(|| self.endpoint());
        // Match Pi's direct ChatGPT grant detection, not arbitrary bearer-auth
        // gateways. Keep credential inspection inside the provider, never in
        // public model metadata or the semantic request.
        let base_url = request
            .model_spec
            .as_ref()
            .and_then(|model| model.base_url.as_deref())
            .unwrap_or(&self.config.base_url);
        let chatgpt_sign_in = self.config.provider_id.as_str() == "openai"
            && base_url == "https://api.openai.com/v1"
            && self
                .config
                .api_key
                .as_deref()
                .is_some_and(|key| !key.starts_with("sk-"));
        let body = request_body_with_options(&request, cache_retention, chatgpt_sign_in)?;
        let payload =
            raw_payload_adapter::build_request(serde_json::to_vec(&body).map_err(|error| {
                ProviderError::Failure(format!(
                    "failed to encode OpenAI Responses request: {error}"
                ))
            })?)?;
        let payload = context.before_provider_request(&signal, payload).await?;
        let response = post_json_with_provider_hooks(
            self.transport.as_ref(),
            &context,
            &endpoint,
            headers,
            &payload,
            signal.clone(),
        )
        .await
        .map_err(map_transport_error)?;
        if !(200..300).contains(&response.status) {
            let message = read_error_response(response)
                .await
                .map_err(map_transport_error)?;
            return Err(ProviderError::Failure(message));
        }
        if !response
            .content_type
            .as_deref()
            .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"))
        {
            return Err(ProviderError::Protocol(format!(
                "unexpected Content-Type {:?}; expected text/event-stream",
                response.content_type.as_deref().unwrap_or("<missing>")
            )));
        }

        let grammar = grammar_properties(&request)?;
        let effort = configuration_effort(&request, chatgpt_sign_in);
        let model_spec = request.model_spec.clone();
        let service_tier = request.service_tier.clone();
        Ok(Box::pin(
            stream_with_options(
                self.config.provider_id.clone(),
                request.model,
                OPENAI_RESPONSES_API,
                response.body,
                signal,
                grammar,
                model_spec,
                service_tier,
                false,
            )
            .map(move |event| {
                event.map(|mut event| {
                    if let StreamEvent::Start { metadata } = &mut event {
                        metadata.provider_thinking_level.clone_from(&effort);
                    }
                    event
                })
            }),
        ))
    }
}

fn responses_endpoint(base: &str) -> String {
    let base = base.trim();
    let suffix_start = [base.find('?'), base.find('#')]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(base.len());
    let (path, suffix) = base.split_at(suffix_start);
    let path = path.trim_end_matches('/');
    if path.ends_with("/responses") {
        format!("{path}{suffix}")
    } else {
        format!("{path}/responses{suffix}")
    }
}

/// Projects semantic messages without a target model. Model-bound signatures
/// are omitted; normal provider requests use the model-aware replay path.
pub fn input_items(messages: &[Message]) -> Vec<Value> {
    replay::balanced(messages, None)
        .iter()
        .enumerate()
        .flat_map(|(position, message)| replay::project(message, None, position))
        .collect()
}

/// Projects semantic tools into OpenAI Responses function definitions.
pub fn tools(tools: &[ToolSpec]) -> Result<Vec<Value>, ProviderError> {
    tools_with_compat(tools, true, false, false, false)
}

fn tools_with_compat(
    tools: &[ToolSpec],
    supports_strict_mode: bool,
    supports_grammar: bool,
    defer_loading: bool,
    strict_null: bool,
) -> Result<Vec<Value>, ProviderError> {
    tools
        .iter()
        .map(|tool| {
            let mut value = if let Some(grammar) =
                pi_provider::resolve_grammar_sampling(tool, supports_grammar)
                    .map_err(ProviderError::Protocol)?
            {
                json!({
                    "type": "custom",
                    "name": tool.name,
                    "description": tool.description,
                    "format": {
                        "type": "grammar",
                        "syntax": grammar.format,
                        "definition": grammar.definition
                    }
                })
            } else {
                let strict = pi_provider::resolve_json_schema_sampling(tool, supports_strict_mode)
                    .map_err(ProviderError::Protocol)?;
                let parameters = raw_value(&tool.parameters)?;
                let mut value = json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": strict.as_ref().unwrap_or(&parameters)
                });
                if supports_strict_mode {
                    value["strict"] = if strict.is_some() {
                        Value::Bool(true)
                    } else if strict_null {
                        Value::Null
                    } else {
                        Value::Bool(false)
                    };
                }
                value
            };
            if defer_loading {
                value["defer_loading"] = Value::Bool(true);
            }
            Ok(value)
        })
        .collect()
}

pub fn grammar_properties(
    request: &ProviderRequest,
) -> Result<BTreeMap<String, String>, ProviderError> {
    let mut specs = request.tools.clone();
    let mut seen: HashSet<String> = specs.iter().map(|tool| tool.name.clone()).collect();
    for message in &request.messages {
        if let Message::System(system) = message {
            for decl in system.tools_added.iter().flatten() {
                if seen.insert(decl.name.clone()) {
                    specs.push(tool_spec_from_declaration(decl));
                }
            }
        }
    }
    pi_provider::grammar_tool_input_properties(
        &specs,
        ResolvedOpenAiResponsesCompat::for_request(request).supports_open_ai_grammar_tools,
    )
    .map_err(ProviderError::Protocol)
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

/// Projects a semantic request into an OpenAI Responses payload.
pub fn request_body(request: &ProviderRequest) -> Result<Value, ProviderError> {
    request_body_with_options(
        request,
        resolve_cache_retention(request.cache_retention, None),
        false,
    )
}

/// Projects a semantic request into an Azure OpenAI Responses payload.
///
/// Matches `legacy/pi/packages/ai/src/api/azure-openai-responses.ts`: defaults
/// `supportsStrictMode` to `true`, omits `prompt_cache_retention` and
/// `prompt_cache_options`, and emits `prompt_cache_key` whenever
/// `promptCacheKeyMode != disabled`.
pub fn azure_request_body(request: &ProviderRequest) -> Result<Value, ProviderError> {
    let compat = ResolvedOpenAiResponsesCompat::for_azure_request(request);
    let prepared = prepare_responses_prompt(request, &compat, None, false)?;
    let mut payload = json!({
        "model": request.model.as_str(),
        "input": prepared.input,
        "stream": true,
        "store": false
    });
    if !prepared.request_tools.is_empty() {
        payload["tools"] = Value::Array(prepared.request_tools);
    }
    if compat.prompt_cache_key_mode != PromptCacheKeyMode::Disabled
        && let Some(session_id) = &request.session_id
    {
        payload["prompt_cache_key"] = Value::String(clamp_prompt_cache_key(session_id));
    }
    if let Some(max_tokens) = request.max_output_tokens {
        payload["max_output_tokens"] = json!(max_tokens.max(16));
    }
    if let Some(service_tier) = &request.service_tier {
        payload["service_tier"] = json!(service_tier);
    }
    apply_reasoning_fields(&mut payload, request, None, None, false);
    apply_sampling_params_to_payload(&mut payload, request)?;
    Ok(payload)
}

/// Projects a semantic request into a ChatGPT Codex Responses payload and returns
/// any mid-conversation `provider_thinking_level` to stamp onto the response.
///
/// Matches `legacy/pi/packages/ai/src/api/openai-codex-responses.ts`:
/// - places the system prompt in a leading `developer`/`system` input item rather than
///   top-level `instructions` (GPT-6.2+ prompt cache reuse, #12273),
/// - pins initial effort for `supportsMidConvoEffort` (`effortBaseline: "initial"`, #12361),
/// - emits clamped `prompt_cache_key`, `max_output_tokens` (min 16), `text.verbosity = "low"`,
///   `service_tier`, and `Off`-level reasoning when the model supports it.
pub(crate) fn codex_request_body_and_effort(
    request: &ProviderRequest,
    cache_retention: CacheRetention,
) -> Result<(Value, Option<String>), ProviderError> {
    let compat = ResolvedOpenAiResponsesCompat::for_codex_request(request);
    let config_effort = codex_configuration_effort(request, &compat);
    let prepared = prepare_responses_prompt(request, &compat, config_effort.as_deref(), true)?;
    let mut payload = json!({
        "model": request.model.as_str(),
        "input": prepared.input,
        "stream": true,
        "store": false,
        "tool_choice": "auto",
        "parallel_tool_calls": true,
        "text": {"verbosity": "low"},
        "include": ["reasoning.encrypted_content"]
    });
    if cache_retention != CacheRetention::None
        && compat.prompt_cache_key_mode != PromptCacheKeyMode::Disabled
        && let Some(session_id) = &request.session_id
    {
        payload["prompt_cache_key"] = Value::String(clamp_prompt_cache_key(session_id));
    }
    if let Some(max_tokens) = request.max_output_tokens
        && compat.supports_max_output_tokens
    {
        payload["max_output_tokens"] = json!(max_tokens.max(16));
    }
    if let Some(service_tier) = &request.service_tier {
        payload["service_tier"] = json!(service_tier);
    }
    if !prepared.request_tools.is_empty() {
        payload["tools"] = Value::Array(prepared.request_tools);
    }
    apply_reasoning_fields(
        &mut payload,
        request,
        config_effort.as_deref(),
        prepared.request_effort_baseline.as_deref(),
        true,
    );
    apply_sampling_params_to_payload(&mut payload, request)?;
    Ok((payload, config_effort))
}

fn request_body_with_options(
    request: &ProviderRequest,
    cache_retention: CacheRetention,
    chatgpt_sign_in: bool,
) -> Result<Value, ProviderError> {
    let compat = ResolvedOpenAiResponsesCompat::for_request(request);
    let configuration_effort = configuration_effort(request, chatgpt_sign_in);
    let prepared =
        prepare_responses_prompt(request, &compat, configuration_effort.as_deref(), false)?;
    let mut payload = json!({
        "model": request.model.as_str(),
        "input": prepared.input,
        "stream": true,
        "store": false
    });
    if !prepared.request_tools.is_empty() {
        payload["tools"] = Value::Array(prepared.request_tools);
    }
    if let Some(service_tier) = &request.service_tier {
        payload["service_tier"] = json!(service_tier);
    }
    apply_reasoning_fields(
        &mut payload,
        request,
        configuration_effort.as_deref(),
        None,
        false,
    );
    if let Some(max_tokens) = request.max_output_tokens
        && compat.supports_max_output_tokens
        && !chatgpt_sign_in
    {
        payload["max_output_tokens"] = json!(max_tokens.max(16));
    }
    if cache_retention != CacheRetention::None
        && compat.prompt_cache_key_mode != PromptCacheKeyMode::Disabled
        && let Some(session_id) = &request.session_id
    {
        payload["prompt_cache_key"] = Value::String(clamp_prompt_cache_key(session_id));
    }
    if !chatgpt_sign_in {
        match cache_retention {
            CacheRetention::None if compat.supports_explicit_prompt_cache_mode => {
                payload["prompt_cache_options"] = json!({"mode": "explicit"});
            }
            CacheRetention::Long if compat.supports_long_cache_retention => {
                if compat.supports_explicit_prompt_cache_mode {
                    payload["prompt_cache_options"] = json!({"ttl": "30m"});
                } else {
                    payload["prompt_cache_retention"] = json!("24h");
                }
            }
            _ => {}
        }
    }
    // Model + request samplingParams are applied last so explicit keys win.
    apply_sampling_params_to_payload(&mut payload, request)?;
    Ok(payload)
}

fn apply_sampling_params_to_payload(
    payload: &mut Value,
    request: &ProviderRequest,
) -> Result<(), ProviderError> {
    let resolved = resolve_sampling_params(
        request.model_spec.as_ref(),
        request.thinking_level,
        &request.sampling_params,
    );
    if let Value::Object(payload) = payload {
        for (name, value) in resolved {
            payload.insert(name, raw_value(&value)?);
        }
    }
    Ok(())
}

fn apply_reasoning_fields(
    payload: &mut Value,
    request: &ProviderRequest,
    configuration_effort: Option<&str>,
    effort_baseline: Option<&str>,
    codex: bool,
) {
    let model_reasoning = request
        .model_spec
        .as_ref()
        .is_none_or(|model| model.reasoning);
    if !model_reasoning {
        return;
    }
    if request.thinking_level != pi_core::ThinkingLevel::Off {
        let effort = effort_baseline.map(str::to_owned).or_else(|| {
            if let Some(model) = request.model_spec.as_ref() {
                if let Some(mapped) = model
                    .thinking_level_map
                    .get(request.thinking_level.as_str())
                {
                    mapped.clone()
                } else {
                    Some(
                        model
                            .clamp_thinking_level(request.thinking_level)
                            .as_str()
                            .to_string(),
                    )
                }
            } else {
                Some(request.thinking_level.as_str().to_string())
            }
        });
        if let Some(effort) = effort {
            let wire_effort = if !codex && configuration_effort.is_some() {
                "medium"
            } else {
                effort.as_str()
            };
            payload["reasoning"] = json!({
                "effort": wire_effort,
                "summary": "auto"
            });
            payload["include"] = json!(["reasoning.encrypted_content"]);
        }
    } else if let Some(model) = request.model_spec.as_ref().filter(|model| model.reasoning)
        && (codex || model.provider.as_str() != "github-copilot")
        && model.thinking_level_map.get("off") != Some(&None)
    {
        let off_effort = model
            .thinking_level_map
            .get("off")
            .and_then(Clone::clone)
            .unwrap_or_else(|| "none".to_string());
        payload["reasoning"] = json!({ "effort": off_effort });
    }
    if let Some(model) = request.model_spec.as_ref()
        && model.reasoning
        && model.provider.as_str() == "xai"
    {
        payload["include"] = json!(["reasoning.encrypted_content"]);
    }
}

fn raw_value(value: &serde_json::value::RawValue) -> Result<Value, ProviderError> {
    serde_json::from_str(value.get()).map_err(|error| ProviderError::Protocol(error.to_string()))
}

fn configuration_effort(request: &ProviderRequest, chatgpt_sign_in: bool) -> Option<String> {
    if chatgpt_sign_in
        || request.thinking_level == pi_core::ThinkingLevel::Off
        || !ResolvedOpenAiResponsesCompat::for_request(request).supports_mid_convo_effort
    {
        return None;
    }
    let model = request.model_spec.as_ref()?;
    if !model.reasoning || model.api != OPENAI_RESPONSES_API {
        return None;
    }
    match model
        .thinking_level_map
        .get(request.thinking_level.as_str())
    {
        Some(Some(mapped)) => Some(mapped.clone()),
        Some(None) => None,
        None => Some(
            model
                .clamp_thinking_level(request.thinking_level)
                .as_str()
                .into(),
        ),
    }
}

fn codex_configuration_effort(
    request: &ProviderRequest,
    compat: &ResolvedOpenAiResponsesCompat,
) -> Option<String> {
    if !compat.supports_mid_convo_effort || request.thinking_level == pi_core::ThinkingLevel::Off {
        return None;
    }
    let model = request.model_spec.as_ref()?;
    if !model.reasoning {
        return None;
    }
    match model
        .thinking_level_map
        .get(request.thinking_level.as_str())
    {
        Some(Some(mapped)) => Some(mapped.clone()),
        Some(None) => None,
        None => Some(
            model
                .clamp_thinking_level(request.thinking_level)
                .as_str()
                .into(),
        ),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResponsesToolSupport {
    None,
    Additions,
    Changes,
}

fn responses_tool_support(compat: &ResolvedOpenAiResponsesCompat) -> ResponsesToolSupport {
    if compat.supports_mid_convo_system_messages && compat.supports_additional_tools {
        ResponsesToolSupport::Changes
    } else if compat.supports_tool_search {
        ResponsesToolSupport::Additions
    } else {
        ResponsesToolSupport::None
    }
}

fn render_incremental_tools_notice(unavailable: &HashSet<String>) -> String {
    let notice = "This is an incremental tools update. Previously declared tools remain available unless explicitly marked unavailable. A tool declared again here is available again, and its latest definition replaces the earlier one.";
    if unavailable.is_empty() {
        notice.to_string()
    } else {
        let mut names: Vec<&str> = unavailable.iter().map(String::as_str).collect();
        names.sort_unstable();
        format!("{notice}\nStill unavailable: {}.", names.join(", "))
    }
}

fn render_tool_removal_notice(names: &[String]) -> String {
    let list = names
        .iter()
        .map(|name| format!("- {name}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!("The following tools are no longer available. Do not call them:\n{list}")
}

struct PreparedResponsesPrompt {
    input: Vec<Value>,
    request_tools: Vec<Value>,
    request_effort_baseline: Option<String>,
}

fn find_last_non_additive_tool_change(systems: &[&SystemMessage]) -> Option<usize> {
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

fn prepare_responses_prompt(
    request: &ProviderRequest,
    compat: &ResolvedOpenAiResponsesCompat,
    configuration_effort: Option<&str>,
    effort_baseline_initial: bool,
) -> Result<PreparedResponsesPrompt, ProviderError> {
    let instruction_role = if compat.supports_developer_role
        && request
            .model_spec
            .as_ref()
            .is_some_and(|model| model.reasoning)
    {
        "developer"
    } else {
        "system"
    };
    let tool_support = responses_tool_support(compat);
    let balanced = replay::balanced(&request.messages, request.model_spec.as_ref());

    let legacy_deferred_names = legacy_deferred_tool_names(request, compat);
    let has_system_tool_deltas = balanced.iter().any(|message| {
        matches!(
            message,
            Message::System(system)
                if system.tools_added.as_ref().is_some_and(|v| !v.is_empty())
                    || system.tools_removed.as_ref().is_some_and(|v| !v.is_empty())
        )
    });

    // Build effective initial tools (from request.tools minus any tools deferred via legacy added_tool_names).
    let initial_request_tools: Vec<ToolSpec> = request
        .tools
        .iter()
        .filter(|tool| !legacy_deferred_names.contains(&tool.name))
        .cloned()
        .collect();

    // Collect system messages in transcript order to resolve top-level vs in-place tool declarations.
    let system_messages: Vec<&SystemMessage> = balanced
        .iter()
        .filter_map(|message| match message {
            Message::System(system) => Some(system),
            _ => None,
        })
        .collect();
    let leading_system = matches!(balanced.first(), Some(Message::System(_)));

    let (top_level_tools, folded_system_messages) = if has_system_tool_deltas {
        match tool_support {
            ResponsesToolSupport::None => {
                let current = SystemMessage::current_tools(&balanced)
                    .into_iter()
                    .map(|decl| tool_spec_from_declaration(&decl))
                    .collect::<Vec<_>>();
                (current, system_messages.len())
            }
            ResponsesToolSupport::Changes => (Vec::new(), 0),
            ResponsesToolSupport::Additions => {
                let folded = std::cmp::max(
                    usize::from(leading_system),
                    find_last_non_additive_tool_change(&system_messages)
                        .map_or(0, |index| index + 1),
                );
                let mut current: Vec<ToolSpec> = Vec::new();
                for system in system_messages.iter().take(folded) {
                    for removed in system.tools_removed.iter().flatten() {
                        current.retain(|tool| tool.name != removed.name);
                    }
                    for added in system.tools_added.iter().flatten() {
                        if let Some(existing) =
                            current.iter_mut().find(|tool| tool.name == added.name)
                        {
                            *existing = tool_spec_from_declaration(added);
                        } else {
                            current.push(tool_spec_from_declaration(added));
                        }
                    }
                }
                (current, folded)
            }
        }
    } else if tool_support == ResponsesToolSupport::Changes && !initial_request_tools.is_empty() {
        // When supportsMidConvoSystemMessages && supportsAdditionalTools are both active,
        // emit initial tools in a leading additional_tools item rather than top-level `tools`
        // so later mid-conversation tool changes can replace or add definitions cleanly.
        (Vec::new(), 0)
    } else {
        (initial_request_tools.clone(), system_messages.len())
    };

    let mut items = Vec::new();
    let mut declared_additional_tools = false;
    let mut unavailable_tools: HashSet<String> = HashSet::new();
    let mut loaded_legacy_tools: HashSet<String> = HashSet::new();

    // Emit initial tools in-place when Changes mode is active without leading SystemMessage.tools_added.
    if !has_system_tool_deltas
        && tool_support == ResponsesToolSupport::Changes
        && !initial_request_tools.is_empty()
    {
        declared_additional_tools = true;
        items.push(json!({
            "type": "additional_tools",
            "role": "developer",
            "tools": tools_with_compat(
                &initial_request_tools,
                compat.supports_strict_mode,
                compat.supports_open_ai_grammar_tools,
                false,
                compat.default_strict_null,
            )?
        }));
    }

    let leading_prompt = if compat.supports_mid_convo_system_messages {
        request.system_prompt.clone()
    } else {
        pi_core::SystemMessage::fold(&request.system_prompt, &request.messages)
    };
    if !leading_prompt.is_empty() {
        items.push(json!({"role": instruction_role, "content": leading_prompt}));
    }

    let by_name = request
        .tools
        .iter()
        .map(|tool| (tool.name.as_str(), tool))
        .collect::<HashMap<_, _>>();

    let mut request_effort_baseline: Option<String> = None;
    let mut previous_effort: Option<String> = None;
    let mut push_configuration_update = |items: &mut Vec<Value>, effort: &str| {
        if effort_baseline_initial {
            if previous_effort.as_deref() == Some(effort) {
                return;
            }
            previous_effort = Some(effort.to_string());
            if request_effort_baseline.is_none() {
                request_effort_baseline = Some(effort.to_string());
                return;
            }
        }
        items.push(json!({"type": "configuration_update", "reasoning": {"effort": effort}}));
    };

    let mut system_index = 0usize;
    let mut msg_index = 0usize;
    for (source_index, message) in balanced.iter().enumerate() {
        let is_leading_system = source_index == 0 && matches!(message, Message::System(_));
        if let Message::System(system) = message {
            let anchors_tool_changes = system_index >= folded_system_messages;
            system_index += 1;
            if compat.supports_mid_convo_system_messages || has_system_tool_deltas {
                if anchors_tool_changes
                    && let Some(added) = system.tools_added.as_ref().filter(|v| !v.is_empty())
                {
                    let added_specs: Vec<ToolSpec> =
                        added.iter().map(tool_spec_from_declaration).collect();
                    for tool in &added_specs {
                        unavailable_tools.remove(&tool.name);
                    }
                    match tool_support {
                        ResponsesToolSupport::Changes => {
                            if declared_additional_tools {
                                items.push(json!({
                                    "role": instruction_role,
                                    "content": render_incremental_tools_notice(&unavailable_tools)
                                }));
                            }
                            declared_additional_tools = true;
                            items.push(json!({
                                "type": "additional_tools",
                                "role": "developer",
                                "tools": tools_with_compat(
                                    &added_specs,
                                    compat.supports_strict_mode,
                                    compat.supports_open_ai_grammar_tools,
                                    false,
                                    compat.default_strict_null,
                                )?
                            }));
                        }
                        ResponsesToolSupport::Additions => {
                            let names: Vec<&str> =
                                added_specs.iter().map(|t| t.name.as_str()).collect();
                            let call_id = format!(
                                "pi_tool_load_{}",
                                replay::short_hash(&format!(
                                    "system:{msg_index}:{}",
                                    names.join(",")
                                ))
                            );
                            items.push(json!({
                                "type": "tool_search_call",
                                "call_id": call_id,
                                "execution": "client",
                                "status": "completed",
                                "arguments": {"query": names.join(" "), "limit": names.len()}
                            }));
                            items.push(json!({
                                "type": "tool_search_output",
                                "call_id": call_id,
                                "execution": "client",
                                "status": "completed",
                                "tools": tools_with_compat(
                                    &added_specs,
                                    compat.supports_strict_mode,
                                    compat.supports_open_ai_grammar_tools,
                                    true,
                                    compat.default_strict_null,
                                )?
                            }));
                        }
                        ResponsesToolSupport::None => {}
                    }
                }

                if compat.supports_mid_convo_system_messages {
                    let mut parts = Vec::new();
                    let base_text = if is_leading_system && request.system_prompt.is_empty() {
                        system.render()
                    } else {
                        let mut p = vec![system.instruction_text()];
                        p.extend(system.sections.iter().map(|(name, value)| match value {
                            Some(text) => {
                                format!("Updated system prompt section \"{name}\":\n\n{text}")
                            }
                            None => format!("Removed system prompt section \"{name}\"."),
                        }));
                        p.into_iter()
                            .filter(|part| !part.is_empty())
                            .collect::<Vec<_>>()
                            .join("\n\n")
                    };
                    if !base_text.is_empty() {
                        parts.push(base_text);
                    }
                    if anchors_tool_changes {
                        let added_names: HashSet<&str> = system
                            .tools_added
                            .iter()
                            .flatten()
                            .map(|t| t.name.as_str())
                            .collect();
                        let removed: Vec<String> = system
                            .tools_removed
                            .iter()
                            .flatten()
                            .map(|t| t.name.clone())
                            .filter(|name| !added_names.contains(name.as_str()))
                            .collect();
                        if !removed.is_empty() {
                            parts.push(render_tool_removal_notice(&removed));
                            for name in removed {
                                unavailable_tools.insert(name);
                            }
                        }
                    }
                    let text = parts.join("\n\n");
                    if !text.is_empty() {
                        items.push(json!({"role": instruction_role, "content": text}));
                    }
                }
            }
            if !is_leading_system {
                msg_index += 1;
            }
            continue;
        }

        let projected = replay::project(
            message,
            request.model_spec.as_ref(),
            source_index.saturating_sub(usize::from(leading_system)),
        );
        if !projected.is_empty()
            && configuration_effort.is_some()
            && let Message::Assistant(assistant) = message
            && request.model_spec.as_ref().is_some_and(|model| {
                assistant.provider == model.provider
                    && assistant.api == model.api
                    && assistant.model == model.id
            })
            && let Some(effort) = &assistant.provider_thinking_level
        {
            push_configuration_update(&mut items, effort);
        }
        items.extend(projected);

        // Legacy fallback: honor ToolResultMessage.added_tool_names when callers use it.
        if let Message::ToolResult(result) = message {
            let deferred = result
                .added_tool_names
                .iter()
                .flatten()
                .filter(|name| loaded_legacy_tools.insert((*name).clone()))
                .filter_map(|name| by_name.get(name.as_str()).copied().cloned())
                .collect::<Vec<_>>();
            if !deferred.is_empty() {
                if compat.supports_additional_tools {
                    if declared_additional_tools {
                        items.push(json!({
                            "role": instruction_role,
                            "content": render_incremental_tools_notice(&unavailable_tools)
                        }));
                    }
                    declared_additional_tools = true;
                    items.push(json!({
                        "type": "additional_tools",
                        "role": "developer",
                        "tools": tools_with_compat(
                            &deferred,
                            compat.supports_strict_mode,
                            compat.supports_open_ai_grammar_tools,
                            false,
                            compat.default_strict_null,
                        )?
                    }));
                } else if compat.supports_tool_search {
                    let names = deferred
                        .iter()
                        .map(|tool| tool.name.as_str())
                        .collect::<Vec<_>>();
                    let call_id = format!(
                        "pi_tool_load_{}",
                        replay::short_hash(&format!("tool:{msg_index}:{}", names.join(",")))
                    );
                    items.push(json!({
                        "type": "tool_search_call",
                        "call_id": call_id,
                        "execution": "client",
                        "status": "completed",
                        "arguments": {"query": names.join(" "), "limit": names.len()}
                    }));
                    items.push(json!({
                        "type": "tool_search_output",
                        "call_id": call_id,
                        "execution": "client",
                        "status": "completed",
                        "tools": tools_with_compat(
                            &deferred,
                            compat.supports_strict_mode,
                            compat.supports_open_ai_grammar_tools,
                            true,
                            compat.default_strict_null,
                        )?
                    }));
                }
            }
        }
        msg_index += 1;
    }

    if let Some(effort) = configuration_effort {
        push_configuration_update(&mut items, effort);
    }

    apply_grammar_replay(&mut items, request, &grammar_properties(request)?)?;
    let request_tools = tools_with_compat(
        &top_level_tools,
        compat.supports_strict_mode,
        compat.supports_open_ai_grammar_tools,
        false,
        compat.default_strict_null,
    )?;

    Ok(PreparedResponsesPrompt {
        input: items,
        request_tools,
        request_effort_baseline,
    })
}

fn legacy_deferred_tool_names(
    request: &ProviderRequest,
    compat: &ResolvedOpenAiResponsesCompat,
) -> HashSet<String> {
    if !compat.supports_additional_tools && !compat.supports_tool_search {
        return HashSet::new();
    }
    request
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(message) => message.added_tool_names.as_ref(),
            _ => None,
        })
        .flatten()
        .cloned()
        .collect()
}

fn apply_grammar_replay(
    items: &mut [Value],
    request: &ProviderRequest,
    properties: &BTreeMap<String, String>,
) -> Result<(), ProviderError> {
    let mut calls = std::collections::HashSet::new();
    for message in &request.messages {
        if let Message::ToolResult(result) = message
            && properties.contains_key(&result.tool_name)
        {
            calls.insert(
                result
                    .tool_call_id
                    .as_str()
                    .split('|')
                    .next()
                    .unwrap_or_default()
                    .to_string(),
            );
        }
    }
    for item in items {
        if item["type"] == "function_call" {
            let name = item["name"].as_str().unwrap_or_default();
            if let Some(property) = properties.get(name) {
                let arguments: Value =
                    serde_json::from_str(item["arguments"].as_str().unwrap_or("{}"))
                        .map_err(|error| ProviderError::Protocol(error.to_string()))?;
                let input = arguments[property].as_str().ok_or_else(||ProviderError::Protocol(format!("Grammar tool call \"{name}\" requires argument \"{property}\" to be a string.")))?.to_string();
                calls.insert(item["call_id"].as_str().unwrap_or_default().to_string());
                let object = item
                    .as_object_mut()
                    .expect("projected tool calls are objects");
                object.remove("arguments");
                if object
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.starts_with("ctc_"))
                {
                    object.remove("id");
                }
                object.insert("type".into(), json!("custom_tool_call"));
                object.insert("input".into(), json!(input));
            } else if item["id"].as_str().is_some_and(|id| !id.starts_with("fc_")) {
                item.as_object_mut()
                    .expect("projected tool calls are objects")
                    .remove("id");
            }
        } else if item["type"] == "function_call_output"
            && item["call_id"]
                .as_str()
                .is_some_and(|id| calls.contains(id))
        {
            item["type"] = json!("custom_tool_call_output");
        }
    }
    Ok(())
}

/// Adapts an accepted OpenAI Responses SSE body into the semantic provider stream.
pub fn stream(
    provider: ProviderId,
    model: pi_core::ModelId,
    api: impl Into<String>,
    body: HttpBodyStream,
    signal: AbortSignal,
) -> ProviderStream {
    stream_with_grammar(provider, model, api, body, signal, BTreeMap::new())
}

pub fn stream_with_grammar(
    provider: ProviderId,
    model: pi_core::ModelId,
    api: impl Into<String>,
    body: HttpBodyStream,
    signal: AbortSignal,
    grammar: BTreeMap<String, String>,
) -> ProviderStream {
    stream_with_options(
        provider, model, api, body, signal, grammar, None, None, false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn stream_with_options(
    provider: ProviderId,
    model: pi_core::ModelId,
    api: impl Into<String>,
    mut body: HttpBodyStream,
    signal: AbortSignal,
    grammar: BTreeMap<String, String>,
    model_spec: Option<ModelSpec>,
    service_tier: Option<String>,
    is_codex: bool,
) -> ProviderStream {
    let api = api.into();
    Box::pin(stream! {
        yield Ok(StreamEvent::Start {
            metadata: ResponseMetadata::new(provider, model.clone(), api, now_ms()),
        });
        let mut decoder = SseDecoder::new();
        let mut state = StreamState::new(&model)
            .with_grammar(grammar)
            .with_service_tier_pricing(model_spec, service_tier, is_codex);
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
                        if event.data == "[DONE]" {
                            for event in state.finish() { yield Ok(event); }
                            if let Some(error) = state.take_pending_error() { yield Err(error); }
                            return;
                        }
                        match state.consume(&event.data) {
                            Ok(events) => {
                                let done = events.iter().any(|event| matches!(event, StreamEvent::Done { .. }));
                                let pending_error = state.take_pending_error();
                                for event in events { yield Ok(event); }
                                if let Some(error) = pending_error { yield Err(error); return; }
                                if done { return; }
                            }
                            Err(error) => { yield Err(error); return; }
                        }
                    }
                }
                Some(Err(error)) => { yield Err(map_transport_error(error)); return; }
                None => {
                    match decoder.finish() {
                        Ok(Some(event)) if event.data != "[DONE]" => match state.consume(&event.data) {
                            Ok(events) => {
                                let pending_error = state.take_pending_error();
                                for event in events { yield Ok(event); }
                                if let Some(error) = pending_error { yield Err(error); return; }
                            },
                            Err(error) => { yield Err(error); return; }
                        },
                        Ok(_) => {}
                        Err(error) => { yield Err(map_transport_error(error)); return; }
                    }
                    for event in state.finish() { yield Ok(event); }
                    if let Some(error) = state.take_pending_error() { yield Err(error); }
                    return;
                }
            }
        }
    })
}

use state::StreamState;

fn response_usage(response: &Value) -> Usage {
    let usage = response.get("usage").unwrap_or(&Value::Null);
    let input_total = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = usage
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write = usage
        .pointer("/input_tokens_details/cache_write_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Usage {
        input: input_total
            .saturating_sub(cache_read)
            .saturating_sub(cache_write),
        output,
        cache_read,
        cache_write,
        cache_write_1h: None,
        reasoning: usage
            .pointer("/output_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64),
        image_output: None,
        total_tokens: usage
            .get("total_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(input_total + output),
        cost: Default::default(),
    }
}

pub(super) fn resolve_effective_service_tier<'a>(
    response_service_tier: Option<&'a str>,
    request_service_tier: Option<&'a str>,
    is_codex: bool,
) -> Option<&'a str> {
    if is_codex
        && response_service_tier == Some("default")
        && matches!(request_service_tier, Some("flex" | "priority"))
    {
        return request_service_tier;
    }
    response_service_tier.or(request_service_tier)
}

pub(super) fn apply_service_tier_pricing(
    usage: &mut Usage,
    model: &ModelSpec,
    service_tier: Option<&str>,
    is_codex: bool,
) {
    let multiplier: f64 = match service_tier {
        Some("flex") => 0.5,
        Some("priority") => {
            if model.id.as_str() == "gpt-5.5" {
                2.5
            } else {
                2.0
            }
        }
        Some("fast") if !is_codex => {
            if model.id.as_str() == "gpt-5.5" {
                2.5
            } else {
                2.0
            }
        }
        _ => 1.0,
    };
    if (multiplier - 1.0).abs() < f64::EPSILON {
        return;
    }
    let mut cost = model.cost.calculate(usage);
    cost.input *= multiplier;
    cost.output *= multiplier;
    cost.cache_read *= multiplier;
    cost.cache_write *= multiplier;
    cost.total = cost.input + cost.output + cost.cache_read + cost.cache_write;
    cost.total_from_provider = Some(true);
    usage.cost = cost;
}

fn response_affinity_headers(
    request: &ProviderRequest,
    cache_retention: CacheRetention,
) -> BTreeMap<String, String> {
    if cache_retention == CacheRetention::None {
        return BTreeMap::new();
    }
    let Some(session_id) = &request.session_id else {
        return BTreeMap::new();
    };
    match ResolvedOpenAiResponsesCompat::for_request(request).session_affinity_format {
        SessionAffinityFormat::Openrouter => {
            BTreeMap::from([("x-session-id".to_string(), session_id.clone())])
        }
        SessionAffinityFormat::Openai => BTreeMap::from([
            ("session-id".to_string(), session_id.clone()),
            ("x-client-request-id".to_string(), session_id.clone()),
        ]),
        SessionAffinityFormat::OpenaiNosession => {
            BTreeMap::from([("x-client-request-id".to_string(), session_id.clone())])
        }
    }
}

fn map_transport_error(error: TransportError) -> ProviderError {
    error.into_provider_error()
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;
    use pi_core::{AbortHandle, ContentMetadata, ModelId, ModelSpec, ThinkingLevel, UserMessage};
    use pi_plugin::ProviderRequest;

    fn raw(value: Value) -> Arc<serde_json::value::RawValue> {
        pi_core::json::parse_raw_value(&serde_json::to_vec(&value).unwrap()).unwrap()
    }

    #[test]
    fn compatible_endpoint_accepts_root_and_full_urls() {
        let root = OpenAiResponsesCompatibleProvider::new(OpenAiCompatibleConfig::without_api_key(
            "https://api.x.ai/v1",
        ))
        .unwrap();
        assert_eq!(root.endpoint(), "https://api.x.ai/v1/responses");

        let full = OpenAiResponsesCompatibleProvider::new(OpenAiCompatibleConfig::without_api_key(
            "https://gateway.example/responses?api-version=2026-01-01",
        ))
        .unwrap();
        assert_eq!(
            full.endpoint(),
            "https://gateway.example/responses?api-version=2026-01-01"
        );
    }

    #[test]
    fn projects_messages_and_tools_through_the_public_interface() {
        let input = input_items(&[Message::User(UserMessage::text("hello", 0))]);
        assert_eq!(input[0]["content"][0]["type"], "input_text");
    }

    #[test]
    fn models_json_compat_controls_responses_cache_and_affinity() {
        let mut model = ModelSpec::new("custom", "model", "Model", OPENAI_RESPONSES_API);
        model.compat = Some(raw(json!({
            "supportsExplicitPromptCacheMode": true,
            "sessionAffinityFormat": "openrouter"
        })));
        let request = ProviderRequest {
            model: ModelId::new("model"),
            model_spec: Some(model),
            system_prompt: String::new(),
            messages: Vec::new(),
            tools: Vec::new(),
            thinking_level: ThinkingLevel::Off,
            thinking_budgets: None,
            max_output_tokens: None,
            cache_retention: None,
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: Some("session-1".to_string()),
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };

        let body = request_body_with_options(&request, CacheRetention::None, false).unwrap();
        assert_eq!(body["prompt_cache_options"]["mode"], "explicit");
        assert!(body.get("prompt_cache_key").is_none());
        assert_eq!(
            response_affinity_headers(&request, CacheRetention::Short)["x-session-id"],
            "session-1"
        );
    }

    #[test]
    fn response_stream_state_preserves_metadata_namespace_and_failure_status() {
        let mut state = StreamState::new(&ModelId::new("requested-model"));
        let created = state
            .consume(
                r#"{"type":"response.created","response":{"id":"response-1","model":"resolved-model"}}"#,
            )
            .unwrap();
        assert!(matches!(
            &created[0],
            StreamEvent::Metadata { patch }
                if patch.response_id.as_deref() == Some("response-1")
                    && patch.response_model.as_deref() == Some("resolved-model")
        ));

        let added = state
            .consume(
                r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"item-1","call_id":"call-1","name":"echo","namespace":"dynamic"}}"#,
            )
            .unwrap();
        assert!(added.iter().any(|event| matches!(
            event,
            StreamEvent::ContentMetadata {
                metadata: ContentMetadata::ToolCall { namespace: Some(namespace) },
                ..
            } if namespace == "dynamic"
        )));

        let failed = state
            .consume(
                r#"{"type":"response.failed","response":{"id":"response-1","status":"failed","end_turn":false,"error":{"message":"upstream failed"}}}"#,
            )
            .unwrap();
        assert!(failed.iter().any(|event| matches!(
            event,
            StreamEvent::Metadata { patch }
                if patch.raw_stop_reason.as_deref() == Some("failed")
                    && patch.end_turn == Some(false)
        )));
        assert!(matches!(
            state.take_pending_error(),
            Some(ProviderError::Failure(message)) if message == "upstream failed"
        ));
    }

    #[tokio::test]
    async fn adapts_completed_sse_into_semantic_events() {
        let body: HttpBodyStream = Box::pin(stream::iter([Ok(
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n"
                .to_vec(),
        )]));
        let (_, signal) = AbortHandle::new();
        let events = stream(
            ProviderId::new("test"),
            ModelId::new("model"),
            "openai-responses",
            body,
            signal,
        )
        .collect::<Vec<_>>()
        .await;
        assert!(events.iter().any(
            |event| matches!(event, Ok(StreamEvent::TextDelta { delta, .. }) if delta == "hi")
        ));
        assert!(events.iter().any(
            |event| matches!(event, Ok(StreamEvent::Done { usage, .. }) if usage.total_tokens == 2)
        ));
    }

    #[tokio::test]
    async fn response_failure_yields_observed_metadata_before_the_error() {
        let body: HttpBodyStream = Box::pin(stream::iter([Ok(
            b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"response-1\"}}\n\ndata: {\"type\":\"response.failed\",\"response\":{\"id\":\"response-1\",\"status\":\"failed\",\"error\":{\"message\":\"upstream failed\"}}}\n\n"
                .to_vec(),
        )]));
        let (_, signal) = AbortHandle::new();
        let events = stream(
            ProviderId::new("test"),
            ModelId::new("model"),
            "openai-responses",
            body,
            signal,
        )
        .collect::<Vec<_>>()
        .await;

        let failed_metadata = events.iter().position(|event| {
            matches!(
                event,
                Ok(StreamEvent::Metadata { patch })
                    if patch.raw_stop_reason.as_deref() == Some("failed")
            )
        });
        let failure = events.iter().position(|event| {
            matches!(
                event,
                Err(ProviderError::Failure(message)) if message == "upstream failed"
            )
        });
        assert!(
            failed_metadata.is_some_and(|metadata| failure.is_some_and(|error| metadata < error))
        );
    }

    #[test]
    fn replayed_tool_calls_include_completed_status_and_usage_parses_cache_write_tokens() {
        let assistant: Message = serde_json::from_value(json!({
            "role": "assistant",
            "content": [{"type": "toolCall", "id": "call_1|fc_1", "name": "lookup", "arguments": {"q": 1}}],
            "provider": "openai",
            "api": "openai-responses",
            "model": "gpt-6.2-sol",
            "usage": Usage::default(),
            "stopReason": "toolUse",
            "timestamp": 1
        }))
        .unwrap();
        let mut model =
            ModelSpec::new("openai", "gpt-6.2-sol", "GPT-6.2 Sol", OPENAI_RESPONSES_API);
        model.reasoning = true;
        let request = ProviderRequest {
            model: model.id.clone(),
            model_spec: Some(model),
            system_prompt: String::new(),
            messages: vec![assistant],
            tools: Vec::new(),
            thinking_level: ThinkingLevel::High,
            thinking_budgets: None,
            max_output_tokens: None,
            cache_retention: None,
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: None,
            service_tier: Some("priority".to_string()),
            thinking_display: None,
            metadata_user_id: None,
        };
        let body = request_body(&request).unwrap();
        let call = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call")
            .unwrap();
        assert_eq!(call["status"], "completed");
        assert_eq!(body["service_tier"], "priority");

        let usage = response_usage(&json!({
            "usage": {
                "input_tokens": 1000,
                "output_tokens": 120,
                "total_tokens": 1120,
                "input_tokens_details": {
                    "cached_tokens": 300,
                    "cache_write_tokens": 200
                }
            }
        }));
        assert_eq!(usage.input, 500);
        assert_eq!(usage.cache_read, 300);
        assert_eq!(usage.cache_write, 200);
        assert_eq!(usage.output, 120);
    }

    #[test]
    fn non_reasoning_models_and_copilot_off_skip_reasoning_and_tool_choice_is_not_forced() {
        let mut model = ModelSpec::new("github-copilot", "gpt-5", "GPT-5", OPENAI_RESPONSES_API);
        model.reasoning = true;
        let mut req = ProviderRequest {
            model: model.id.clone(),
            model_spec: Some(model),
            system_prompt: String::new(),
            messages: Vec::new(),
            tools: vec![ToolSpec {
                name: "echo".into(),
                label: "Echo".into(),
                description: "Echo".into(),
                parameters: raw(json!({"type": "object"})),
                output_schema: None,
                constrained_sampling: None,
                execution_mode: pi_core::ToolExecutionMode::Parallel,
                prompt_snippet: None,
                prompt_guidelines: vec![],
            }],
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
        assert!(body.get("reasoning").is_none());
        assert!(body.get("tool_choice").is_none());

        req.model_spec.as_mut().unwrap().reasoning = false;
        req.thinking_level = ThinkingLevel::High;
        let body = request_body(&req).unwrap();
        assert!(body.get("reasoning").is_none());
    }

    #[test]
    fn system_message_tool_deltas_emit_additional_tools_and_removal_notices() {
        let mut model =
            ModelSpec::new("openai", "gpt-6.2-sol", "GPT-6.2 Sol", OPENAI_RESPONSES_API);
        model.reasoning = true;
        model.compat = Some(raw(json!({
            "supportsMidConvoSystemMessages": true,
            "supportsAdditionalTools": true
        })));
        let t1 = ToolDeclaration {
            name: "alpha".into(),
            description: "Alpha".into(),
            parameters: raw(json!({"type": "object"})),
            constrained_sampling: None,
        };
        let t2 = ToolDeclaration {
            name: "beta".into(),
            description: "Beta".into(),
            parameters: raw(json!({"type": "object"})),
            constrained_sampling: None,
        };
        let mut head = SystemMessage::text("base", 0);
        head.tools_added = Some(vec![t1]);
        let mut update = SystemMessage::text("update", 2);
        update.tools_added = Some(vec![t2]);
        update.tools_removed = Some(vec![pi_core::ToolReference {
            name: "alpha".into(),
        }]);
        let req = ProviderRequest {
            model: model.id.clone(),
            model_spec: Some(model),
            system_prompt: String::new(),
            messages: vec![
                Message::System(head),
                Message::User(UserMessage::text("hi", 1)),
                Message::System(update),
            ],
            tools: Vec::new(),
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
        assert!(body.get("tools").is_none());
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "additional_tools");
        assert_eq!(input[0]["tools"][0]["name"], "alpha");
        assert!(input.iter().any(|item| {
            item["content"]
                .as_str()
                .is_some_and(|s| s.contains("incremental tools update"))
        }));
        assert!(input.iter().any(|item| {
            item["content"]
                .as_str()
                .is_some_and(|s| s.contains("no longer available") && s.contains("- alpha"))
        }));
    }

    #[test]
    fn terminal_completed_status_checks_failed_cancelled_and_service_tier_pricing() {
        let mut model = ModelSpec::new("openai", "gpt-5.5", "GPT-5.5", OPENAI_RESPONSES_API);
        model.cost.input = 2.0;
        model.cost.output = 10.0;
        let mut state = StreamState::new(&model.id).with_service_tier_pricing(
            Some(model),
            Some("priority".into()),
            false,
        );
        let events = state
            .consume(
                r#"{"type":"response.completed","response":{"status":"completed","service_tier":"priority","usage":{"input_tokens":1000000,"output_tokens":1000000},"input_transformations":[{"type":"reasoning","id":"rs_1","action":"removed","reason":"prefix_mismatch"},{"type":"reasoning","id":"rs_0","action":"removed","reason":"turn_boundary"}]}}"#,
            )
            .unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Metadata { patch } if patch.diagnostics.as_ref().is_some_and(|d| d.len() == 1 && d[0].get().contains("prefix_mismatch") && !d[0].get().contains("turn_boundary"))
        )));
        let Some(StreamEvent::Done { usage, .. }) = events.last() else {
            panic!("expected Done");
        };
        assert_eq!(usage.cost.total_from_provider, Some(true));
        assert!((usage.cost.input - 5.0).abs() < 1e-6);
        assert!((usage.cost.output - 25.0).abs() < 1e-6);

        let mut failed_state = StreamState::new(&ModelId::new("gpt-5.5"));
        let _ = failed_state
            .consume(r#"{"type":"response.completed","response":{"status":"cancelled"}}"#)
            .unwrap();
        assert!(failed_state.take_pending_error().is_some());
    }
}
