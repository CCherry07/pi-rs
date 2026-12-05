#![forbid(unsafe_code)]

//! Google AI Studio provider/catalog and reusable Generative AI wire adapter.

mod catalog;
mod vertex;

pub use catalog::google_models;
pub use vertex::{
    GOOGLE_VERTEX_API, GoogleVertexCompatibleConfig, GoogleVertexCompatibleProvider,
    GoogleVertexPlugin, google_vertex_models,
};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use async_stream::stream;
use async_trait::async_trait;
use futures::StreamExt;
use pi_core::{
    AbortSignal, ContentBlock, Message, PluginId, ProviderId, ResponseMetadata,
    ResponseMetadataPatch, StopReason, StreamEvent, ThinkingLevel, ToolCallId, Usage,
};
use pi_plugin::{
    Provider, ProviderAvailability, ProviderCallContext, ProviderError, ProviderPlugin,
    ProviderRegisterContext, ProviderRequest, ProviderStream,
};
use pi_provider::{
    HttpBodyStream, HttpTransport, ReqwestTransport, SseDecoder, TransformTarget, TransportError,
    insert_header, post_json_with_provider_hooks, read_error_response, transform_messages,
};
use pi_utils::time::unix_timestamp_ms as now_ms;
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

pub const GOOGLE_GENERATIVE_AI_API: &str = "google-generative-ai";
pub(crate) const GOOGLE_PROVIDER_ID: &str = "google";
pub(crate) const GOOGLE_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

/// Built-in Google AI Studio provider and current Pi Gemini catalog.
pub struct GooglePlugin {
    provider: Arc<dyn Provider>,
}

impl GooglePlugin {
    /// Resolve credentials for availability and requests without rebuilding the
    /// published provider catalog.
    pub fn with_credential_source(
        mut self,
        source: Arc<dyn pi_provider::CredentialSource>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        self.provider = Arc::new(pi_provider::CredentialProvider::new(
            self.provider,
            source,
            move |credential| {
                let key = credential
                    .map(|credential| credential.secret.trim())
                    .filter(|secret| !secret.is_empty())
                    .map(str::to_owned);
                let config = key
                    .map_or_else(
                        || GoogleCompatibleConfig::without_api_key(GOOGLE_BASE_URL),
                        |key| GoogleCompatibleConfig::new(GOOGLE_BASE_URL, key),
                    )
                    .provider_id(GOOGLE_PROVIDER_ID);
                Ok(Arc::new(GoogleCompatibleProvider::with_transport(
                    config,
                    Arc::clone(&transport),
                )?))
            },
        ));
        self
    }

    pub fn discover() -> Result<Self, ProviderError> {
        Self::from_stored(None)
    }

    pub fn from_stored(api_key: Option<String>) -> Result<Self, ProviderError> {
        Self::new(env("GEMINI_API_KEY").or(api_key))
    }

    pub fn from_stored_with_transport(
        api_key: Option<String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        Self::new_with_transport(env("GEMINI_API_KEY").or(api_key), transport)
    }

    pub fn new(api_key: Option<String>) -> Result<Self, ProviderError> {
        Self::new_with_transport(api_key, Arc::new(ReqwestTransport::new()))
    }

    pub fn new_with_transport(
        api_key: Option<String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        let config = api_key
            .map_or_else(
                || GoogleCompatibleConfig::without_api_key(GOOGLE_BASE_URL),
                |api_key| GoogleCompatibleConfig::new(GOOGLE_BASE_URL, api_key),
            )
            .provider_id(GOOGLE_PROVIDER_ID);
        Ok(Self {
            provider: Arc::new(GoogleCompatibleProvider::with_transport(config, transport)?),
        })
    }
}

#[pi_plugin::provider_plugin]
impl ProviderPlugin for GooglePlugin {
    fn id(&self) -> PluginId {
        PluginId::new("google-provider")
    }

    fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_provider(self.provider.clone())?;
        for model in google_models() {
            context.register_model(model)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct GoogleCompatibleConfig {
    pub provider_id: ProviderId,
    pub base_url: String,
    pub api_key: Option<String>,
    pub headers: BTreeMap<String, String>,
}

impl GoogleCompatibleConfig {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            provider_id: ProviderId::new("google-compatible"),
            base_url: base_url.into(),
            api_key: Some(api_key.into()),
            headers: BTreeMap::new(),
        }
    }

    pub fn without_api_key(base_url: impl Into<String>) -> Self {
        Self {
            provider_id: ProviderId::new("google-compatible"),
            base_url: base_url.into(),
            api_key: None,
            headers: BTreeMap::new(),
        }
    }

    pub fn provider_id(mut self, provider_id: impl Into<ProviderId>) -> Self {
        self.provider_id = provider_id.into();
        self
    }
}

pub struct GoogleCompatibleProvider {
    config: GoogleCompatibleConfig,
    transport: Arc<dyn HttpTransport>,
}

impl GoogleCompatibleProvider {
    pub fn new(config: GoogleCompatibleConfig) -> Result<Self, ProviderError> {
        Self::with_transport(config, Arc::new(ReqwestTransport::new()))
    }

    pub fn with_transport(
        config: GoogleCompatibleConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        if config.base_url.trim().is_empty() {
            return Err(ProviderError::Failure(
                "Google base URL cannot be empty".to_string(),
            ));
        }
        if config
            .api_key
            .as_ref()
            .is_some_and(|key| key.contains(['\r', '\n']))
        {
            return Err(ProviderError::Failure("invalid Google API key".to_string()));
        }
        Ok(Self { config, transport })
    }

    fn endpoint(&self, model: &str) -> String {
        google_endpoint(&self.config.base_url, model)
    }

    fn headers(&self, request: &ProviderRequest) -> BTreeMap<String, String> {
        let mut headers = self.config.headers.clone();
        insert_header(&mut headers, "Accept", "text/event-stream");
        insert_header(&mut headers, "Content-Type", "application/json");
        if let Some(api_key) = &self.config.api_key {
            insert_header(&mut headers, "x-goog-api-key", api_key);
        }
        for (name, value) in &request.headers {
            insert_header(&mut headers, name, value);
        }
        headers
    }
}

#[async_trait]
impl Provider for GoogleCompatibleProvider {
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
        let headers = self.headers(&request);
        let endpoint = request
            .model_spec
            .as_ref()
            .and_then(|model| model.base_url.as_deref())
            .map(|base_url| google_endpoint(base_url, request.model.as_str()))
            .unwrap_or_else(|| self.endpoint(request.model.as_str()));
        let body = request_body(&request)?;
        let payload =
            raw_payload_adapter::build_request(serde_json::to_vec(&body).map_err(|error| {
                ProviderError::Failure(format!("failed to encode Google request: {error}"))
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
        Ok(google_stream(
            self.config.provider_id.clone(),
            request.model,
            response.body,
            signal,
        ))
    }
}

pub fn request_body(request: &ProviderRequest) -> Result<Value, ProviderError> {
    let mut body = json!({"contents": project_messages(request)});
    let system_prompt = pi_core::SystemMessage::fold(&request.system_prompt, &request.messages);
    if !system_prompt.is_empty() {
        body["systemInstruction"] = json!({"parts": [{"text": system_prompt}]});
    }
    if !request.tools.is_empty() {
        let supports = supports_google_strict_mode(request);
        let mut strict_used = false;
        let declarations = request
            .tools
            .iter()
            .map(|tool| {
                let strict = pi_provider::resolve_json_schema_sampling(tool, supports)
                    .map_err(ProviderError::Protocol)?;
                strict_used |= strict.is_some();
                let mut parameters = strict.unwrap_or(
                    serde_json::from_str(tool.parameters.get())
                        .map_err(|error| ProviderError::Protocol(error.to_string()))?,
                );
                rewrite_const_as_enum(&mut parameters);
                Ok(json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parametersJsonSchema": parameters
                }))
            })
            .collect::<Result<Vec<_>, ProviderError>>()?;
        body["tools"] = json!([{"functionDeclarations": declarations}]);
        if strict_used {
            body["toolConfig"] = json!({"functionCallingConfig": {"mode": "VALIDATED"}});
        }
    }
    let mut generation = serde_json::Map::new();
    if let Some(temperature) = request.sampling_params.get("temperature") {
        let value: Value = serde_json::from_str(temperature.get())
            .map_err(|error| ProviderError::Protocol(error.to_string()))?;
        generation.insert("temperature".to_string(), value);
    }
    if let Some(max_tokens) = request.max_output_tokens {
        generation.insert("maxOutputTokens".to_string(), json!(max_tokens));
    }
    if request
        .model_spec
        .as_ref()
        .is_some_and(|model| model.reasoning)
    {
        generation.insert(
            "thinkingConfig".to_string(),
            google_thinking_config(request),
        );
    }
    if !generation.is_empty() {
        body["generationConfig"] = Value::Object(generation);
    }
    Ok(body)
}

fn project_messages(request: &ProviderRequest) -> Vec<Value> {
    let mut messages = Vec::new();
    let model_id = request.model.as_str();
    let include_tool_call_id = requires_tool_call_id(model_id);
    let supports_multimodal_tool_results = supports_multimodal_function_response(model_id);
    let accepts_images = request
        .model_spec
        .as_ref()
        .is_some_and(|model| model.input.contains(&pi_core::ModelInput::Image));
    let target_provider = request
        .model_spec
        .as_ref()
        .map_or(GOOGLE_PROVIDER_ID, |model| model.provider.as_str());
    let target_api = request
        .model_spec
        .as_ref()
        .map_or(GOOGLE_GENERATIVE_AI_API, |model| model.api.as_str());
    let target = TransformTarget::from_request(
        target_provider,
        target_api,
        &request.model,
        request.model_spec.as_ref(),
    );
    let transformed = transform_messages(
        &request.messages,
        target,
        Some(|id: &str, _: &pi_core::AssistantMessage| {
            if include_tool_call_id {
                normalized_tool_id(id)
            } else {
                id.to_string()
            }
        }),
    );
    for message in &transformed {
        match message {
            Message::System(_) => {}
            Message::User(message) => {
                let parts = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => Some(json!({"text": text.text})),
                        ContentBlock::Image(image) => Some(json!({
                            "inlineData": {"mimeType": image.mime_type, "data": image.data}
                        })),
                        ContentBlock::Thinking(_) | ContentBlock::ToolCall(_) => None,
                    })
                    .collect::<Vec<_>>();
                if !parts.is_empty() {
                    messages.push(json!({"role": "user", "parts": parts}));
                }
            }
            Message::Custom(message) => {
                let parts = message
                    .content
                    .clone()
                    .into_blocks()
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => Some(json!({"text": text.text})),
                        ContentBlock::Image(image) => Some(json!({
                            "inlineData": {"mimeType": image.mime_type, "data": image.data}
                        })),
                        ContentBlock::Thinking(_) | ContentBlock::ToolCall(_) => None,
                    })
                    .collect::<Vec<_>>();
                if !parts.is_empty() {
                    messages.push(json!({"role": "user", "parts": parts}));
                }
            }
            Message::Assistant(message) => {
                let same_model = request.model_spec.as_ref().is_some_and(|model| {
                    message.provider == model.provider && message.model == request.model
                });
                let parts = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => {
                            let signature =
                                usable_google_signature(same_model, text.text_signature.as_deref());
                            if text.text.trim().is_empty() && signature.is_none() {
                                return None;
                            }
                            let mut part = json!({"text": text.text});
                            if let Some(signature) = signature {
                                part["thoughtSignature"] = Value::String(signature.to_string());
                            }
                            Some(part)
                        }
                        ContentBlock::Thinking(thinking) => {
                            let signature = usable_google_signature(
                                same_model,
                                thinking.thinking_signature.as_deref(),
                            );
                            if thinking.thinking.trim().is_empty() && signature.is_none() {
                                return None;
                            }
                            let mut part = if same_model {
                                json!({"text": thinking.thinking, "thought": true})
                            } else {
                                json!({"text": thinking.thinking})
                            };
                            if let Some(signature) = signature {
                                part["thoughtSignature"] = Value::String(signature.to_string());
                            }
                            Some(part)
                        }
                        ContentBlock::ToolCall(call) => {
                            let mut function_call = json!({
                                "name": call.name,
                                "args": call.arguments
                            });
                            if include_tool_call_id {
                                function_call["id"] =
                                    Value::String(normalized_tool_id(call.id.as_str()));
                            }
                            let mut part = json!({"functionCall": function_call});
                            if let Some(signature) = usable_google_signature(
                                same_model,
                                call.thought_signature.as_deref(),
                            ) {
                                part["thoughtSignature"] = Value::String(signature.to_string());
                            }
                            Some(part)
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                if !parts.is_empty() {
                    messages.push(json!({"role": "model", "parts": parts}));
                }
            }
            Message::ToolResult(message) => {
                let text = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => Some(text.text.as_str()),
                        ContentBlock::Thinking(thinking) => Some(thinking.thinking.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let images = if accepts_images {
                    message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Image(image) => Some(json!({
                                "inlineData": {
                                    "mimeType": image.mime_type,
                                    "data": image.data
                                }
                            })),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                let response_text = if !text.is_empty() {
                    text
                } else if images.is_empty() {
                    String::new()
                } else {
                    "(see attached image)".to_string()
                };
                let response = if message.is_error {
                    json!({"error": response_text})
                } else {
                    json!({"output": response_text})
                };
                let mut function_response = json!({
                    "name": message.tool_name,
                    "response": response
                });
                if include_tool_call_id {
                    function_response["id"] =
                        Value::String(normalized_tool_id(message.tool_call_id.as_str()));
                }
                if !images.is_empty() && supports_multimodal_tool_results {
                    function_response["parts"] = Value::Array(images.clone());
                }
                let part = json!({"functionResponse": function_response});
                if let Some(last) = messages.last_mut()
                    && last.get("role").and_then(Value::as_str) == Some("user")
                    && last.pointer("/parts/0/functionResponse").is_some()
                {
                    last["parts"]
                        .as_array_mut()
                        .expect("parts is an array")
                        .push(part);
                } else {
                    messages.push(json!({"role": "user", "parts": [part]}));
                }
                if !images.is_empty() && !supports_multimodal_tool_results {
                    let mut parts = vec![json!({"text": "Tool result image:"})];
                    parts.extend(images);
                    messages.push(json!({"role": "user", "parts": parts}));
                }
            }
        }
    }
    messages
}

fn google_thinking_config(request: &ProviderRequest) -> Value {
    let id = request.model.as_str().to_ascii_lowercase();
    let uses_levels = uses_google_thinking_level(&id);
    let clamped = request
        .model_spec
        .as_ref()
        .map_or(request.thinking_level, |model| {
            model.clamp_thinking_level(request.thinking_level)
        });
    if request.thinking_level == ThinkingLevel::Off || clamped == ThinkingLevel::Off {
        if !uses_levels {
            return json!({"thinkingBudget": 0});
        }
        let fallback = request
            .model_spec
            .as_ref()
            .map_or(ThinkingLevel::Off, |model| {
                model.clamp_thinking_level(ThinkingLevel::Off)
            });
        if fallback == ThinkingLevel::Off {
            return json!({"thinkingBudget": 0});
        }
        let resolved = resolve_google_thinking_level(request.model_spec.as_ref(), fallback);
        return json!({"thinkingLevel": to_google_thinking_level(resolved)});
    }
    let resolved = resolve_google_thinking_level(request.model_spec.as_ref(), clamped);
    if uses_levels {
        json!({
            "includeThoughts": true,
            "thinkingLevel": to_google_thinking_level(resolved)
        })
    } else {
        let budget = google_thinking_budget(&id, resolved, request.thinking_budgets);
        json!({
            "includeThoughts": true,
            "thinkingBudget": budget
        })
    }
}

fn google_stream(
    provider: ProviderId,
    model: pi_core::ModelId,
    body: HttpBodyStream,
    signal: AbortSignal,
) -> ProviderStream {
    stream_response(provider, model, GOOGLE_GENERATIVE_AI_API, body, signal)
}

/// Adapts Google GenerateContent SSE into the semantic provider stream.
///
/// AI Studio and Vertex share the response vocabulary but retain distinct
/// provider/API identities and authentication adapters.
pub fn stream_response(
    provider: ProviderId,
    model: pi_core::ModelId,
    api: impl Into<String>,
    mut body: HttpBodyStream,
    signal: AbortSignal,
) -> ProviderStream {
    let api = api.into();
    let provider_label = if api == GOOGLE_VERTEX_API {
        "Google Vertex"
    } else {
        "Google"
    };
    Box::pin(stream! {
        yield Ok(StreamEvent::Start {
            metadata: ResponseMetadata::new(
                provider,
                model.clone(),
                api,
                now_ms(),
            ),
        });
        let mut decoder = SseDecoder::new();
        let mut state = GoogleStreamState::new(&model, provider_label);
        loop {
            let next = tokio::select! {
                _ = signal.wait() => { yield Err(ProviderError::Aborted); return; }
                next = body.next() => next,
            };
            match next {
                Some(Ok(bytes)) => {
                    let decoded = match decoder.push(&bytes) {
                        Ok(events) => events,
                        Err(error) => { yield Err(map_transport_error(error)); return; }
                    };
                    for event in decoded {
                        match state.consume(&event.data) {
                            Ok(events) => {
                                for event in events { yield Ok(event); }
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

struct GoogleStreamState {
    text_index: Option<usize>,
    thinking_index: Option<usize>,
    next_index: usize,
    next_tool: usize,
    seen_tool_ids: HashSet<String>,
    saw_tool_call: bool,
    usage: Usage,
    reason: Option<StopReason>,
    raw_stop_reason: Option<String>,
    prompt_block_error: Option<String>,
    received_chunks: usize,
    closed: bool,
    saw_finish_reason: bool,
    saw_response_id: bool,
    signatures: HashMap<usize, String>,
    requested_model: String,
    provider_label: &'static str,
}

impl GoogleStreamState {
    fn new(model: &pi_core::ModelId, provider_label: &'static str) -> Self {
        Self {
            text_index: None,
            thinking_index: None,
            next_index: 0,
            next_tool: 0,
            seen_tool_ids: HashSet::new(),
            saw_tool_call: false,
            usage: Usage::default(),
            reason: None,
            raw_stop_reason: None,
            prompt_block_error: None,
            received_chunks: 0,
            closed: false,
            saw_finish_reason: false,
            saw_response_id: false,
            signatures: HashMap::new(),
            requested_model: model.as_str().to_string(),
            provider_label,
        }
    }

    fn consume(&mut self, data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
        let value: Value = serde_json::from_str(data).map_err(|error| {
            ProviderError::Protocol(format!("invalid Google SSE JSON: {error}"))
        })?;
        self.received_chunks += 1;
        if let Some(message) = value.pointer("/error/message").and_then(Value::as_str) {
            return Err(ProviderError::Failure(message.to_string()));
        }
        if self.prompt_block_error.is_none()
            && let Some(feedback) = value.get("promptFeedback")
            && feedback
                .get("blockReason")
                .and_then(Value::as_str)
                .is_some()
        {
            self.prompt_block_error =
                Some(format_prompt_block_error(self.provider_label, feedback));
        }
        self.update_usage(value.get("usageMetadata"));
        let mut events = Vec::new();
        let response_id = if !self.saw_response_id {
            value
                .get("responseId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(|id| {
                    self.saw_response_id = true;
                    id.to_string()
                })
        } else {
            None
        };
        let response_patch = ResponseMetadataPatch {
            response_model: value
                .get("modelVersion")
                .and_then(Value::as_str)
                .filter(|model| *model != self.requested_model.as_str())
                .map(str::to_string),
            response_id,
            ..ResponseMetadataPatch::default()
        };
        if response_patch.response_model.is_some() || response_patch.response_id.is_some() {
            events.push(StreamEvent::Metadata {
                patch: response_patch,
            });
        }
        if let Some(parts) = value
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
        {
            for part in parts {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    let thinking = part.get("thought").and_then(Value::as_bool) == Some(true);
                    let index = if thinking {
                        if let Some(index) = self.text_index.take() {
                            events.push(StreamEvent::TextEnd {
                                content_index: index,
                                text_signature: self.signatures.remove(&index),
                            });
                        }
                        *self.thinking_index.get_or_insert_with(|| {
                            let index = self.next_index;
                            self.next_index += 1;
                            events.push(StreamEvent::ThinkingStart {
                                content_index: index,
                            });
                            index
                        })
                    } else {
                        if let Some(index) = self.thinking_index.take() {
                            events.push(StreamEvent::ThinkingEnd {
                                content_index: index,
                                thinking_signature: self.signatures.remove(&index),
                            });
                        }
                        *self.text_index.get_or_insert_with(|| {
                            let index = self.next_index;
                            self.next_index += 1;
                            events.push(StreamEvent::TextStart {
                                content_index: index,
                            });
                            index
                        })
                    };
                    if let Some(signature) = part
                        .get("thoughtSignature")
                        .and_then(Value::as_str)
                        .filter(|sig| !sig.is_empty())
                    {
                        self.signatures.insert(index, signature.to_string());
                    }
                    if !text.is_empty() {
                        events.push(if thinking {
                            StreamEvent::ThinkingDelta {
                                content_index: index,
                                delta: text.to_string(),
                            }
                        } else {
                            StreamEvent::TextDelta {
                                content_index: index,
                                delta: text.to_string(),
                            }
                        });
                    }
                }
                if let Some(call) = part.get("functionCall") {
                    self.close_text(&mut events);
                    let name = call
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let provided = call
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty());
                    let id = match provided {
                        Some(id) if !self.seen_tool_ids.contains(id) => id.to_string(),
                        _ => {
                            self.next_tool += 1;
                            format!("{name}_{}_{}", now_ms(), self.next_tool)
                        }
                    };
                    self.seen_tool_ids.insert(id.clone());
                    self.saw_tool_call = true;
                    let index = self.next_index;
                    self.next_index += 1;
                    events.push(StreamEvent::ToolCallStart {
                        content_index: index,
                        id: ToolCallId::new(id),
                        name,
                    });
                    events.push(StreamEvent::ToolCallDelta {
                        content_index: index,
                        arguments_delta: call
                            .get("args")
                            .cloned()
                            .unwrap_or_else(|| json!({}))
                            .to_string(),
                    });
                    events.push(StreamEvent::ToolCallEnd {
                        content_index: index,
                        thought_signature: part
                            .get("thoughtSignature")
                            .and_then(Value::as_str)
                            .filter(|sig| !sig.is_empty())
                            .map(str::to_string),
                    });
                }
            }
        }
        if let Some(reason) = value
            .pointer("/candidates/0/finishReason")
            .and_then(Value::as_str)
        {
            self.saw_finish_reason = true;
            self.raw_stop_reason = Some(reason.to_string());
            let mut mapped = map_google_stop_reason(reason);
            if self.saw_tool_call && mapped == StopReason::Stop {
                mapped = StopReason::ToolUse;
            }
            self.reason = Some(mapped);
            events.push(StreamEvent::Metadata {
                patch: ResponseMetadataPatch {
                    raw_stop_reason: Some(reason.to_string()),
                    ..ResponseMetadataPatch::default()
                },
            });
        }
        Ok(events)
    }

    fn close_text(&mut self, events: &mut Vec<StreamEvent>) {
        if let Some(index) = self.thinking_index.take() {
            events.push(StreamEvent::ThinkingEnd {
                content_index: index,
                thinking_signature: self.signatures.remove(&index),
            });
        }
        if let Some(index) = self.text_index.take() {
            events.push(StreamEvent::TextEnd {
                content_index: index,
                text_signature: self.signatures.remove(&index),
            });
        }
    }

    fn update_usage(&mut self, usage: Option<&Value>) {
        let Some(usage) = usage else {
            return;
        };
        let prompt = usage
            .get("promptTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_read = usage
            .get("cachedContentTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let candidates = usage
            .get("candidatesTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let reasoning = usage
            .get("thoughtsTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        self.usage.input = prompt.saturating_sub(cache_read);
        self.usage.output = candidates.saturating_add(reasoning);
        self.usage.cache_read = cache_read;
        self.usage.reasoning = Some(reasoning);
        self.usage.total_tokens = usage
            .get("totalTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(prompt.saturating_add(candidates).saturating_add(reasoning));
    }

    fn finish(&mut self) -> Result<Vec<StreamEvent>, ProviderError> {
        if self.closed {
            return Ok(Vec::new());
        }
        self.closed = true;
        if !self.saw_finish_reason {
            if let Some(block_error) = self.prompt_block_error.take() {
                return Err(ProviderError::Failure(block_error));
            }
            let label = if self.received_chunks == 1 {
                "chunk"
            } else {
                "chunks"
            };
            return Err(ProviderError::Protocol(format!(
                "{} stream ended without a finish reason after receiving {} {}",
                self.provider_label, self.received_chunks, label
            )));
        }
        let reason = self.reason.unwrap_or(StopReason::Stop);
        if matches!(reason, StopReason::Error | StopReason::Aborted) {
            let message = self
                .raw_stop_reason
                .as_deref()
                .map(|raw| format!("Provider stopped with: {raw}"))
                .unwrap_or_else(|| "An unknown error occurred".to_string());
            return Err(ProviderError::Failure(message));
        }
        let mut events = Vec::new();
        self.close_text(&mut events);
        events.push(StreamEvent::Done {
            reason,
            usage: self.usage.clone(),
        });
        Ok(events)
    }
}

fn map_google_stop_reason(reason: &str) -> StopReason {
    match reason {
        "STOP" => StopReason::Stop,
        "MAX_TOKENS" | "CONTINUATION" => StopReason::Length,
        _ => StopReason::Error,
    }
}

fn format_prompt_block_error(provider_label: &str, feedback: &Value) -> String {
    let reason = feedback
        .get("blockReason")
        .and_then(Value::as_str)
        .unwrap_or("unknown reason");
    let mut details = vec![format!("{provider_label} prompt blocked: {reason}")];
    if let Some(msg) = feedback
        .get("blockReasonMessage")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        details.push(msg.to_string());
    }
    if let Some(ratings) = feedback.get("safetyRatings").and_then(Value::as_array) {
        let formatted: Vec<String> = ratings
            .iter()
            .filter_map(|rating| {
                let category = rating.get("category").and_then(Value::as_str)?;
                let prob = rating.get("probability").and_then(Value::as_str);
                Some(match prob {
                    Some(prob) if !prob.is_empty() => format!("{category} ({prob})"),
                    _ => category.to_string(),
                })
            })
            .collect();
        if !formatted.is_empty() {
            let plural = if formatted.len() == 1 { "" } else { "s" };
            details.push(format!("Safety rating{plural}: {}", formatted.join(", ")));
        }
    }
    details.join(". ")
}

fn supports_google_strict_mode(request: &ProviderRequest) -> bool {
    if let Some(override_flag) = request
        .model_spec
        .as_ref()
        .and_then(|model| model.compat.as_ref())
        .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
        .and_then(|compat| compat.get("supportsStrictMode").and_then(Value::as_bool))
    {
        return override_flag;
    }
    gemini_major_version(request.model.as_str()).is_some_and(|major| major >= 3)
}

fn uses_google_thinking_level(lower_id: &str) -> bool {
    is_gemini_3_pro_or_flash(lower_id)
        || gemini_major_version(lower_id).is_some_and(|major| major >= 4)
        || matches!(lower_id, "gemini-flash-latest" | "gemini-flash-lite-latest")
        || is_gemma_4(lower_id)
}

fn is_gemini_3_pro_or_flash(lower_id: &str) -> bool {
    let mut rest = lower_id;
    while let Some(pos) = rest.find("gemini-3") {
        let after = &rest[pos + "gemini-3".len()..];
        let after_minor = if let Some(minor) = after.strip_prefix('.') {
            let digits = minor.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 { &minor[digits..] } else { after }
        } else {
            after
        };
        if after_minor.starts_with("-pro") || after_minor.starts_with("-flash") {
            return true;
        }
        rest = after;
    }
    false
}

fn is_gemma_4(lower_id: &str) -> bool {
    lower_id.contains("gemma-4") || lower_id.contains("gemma4")
}

fn resolve_google_thinking_level(
    model_spec: Option<&pi_core::ModelSpec>,
    level: ThinkingLevel,
) -> &'static str {
    let mapped = model_spec
        .and_then(|model| model.thinking_level_map.get(level.as_str()))
        .and_then(|mapped| mapped.as_deref());
    let resolved = mapped.unwrap_or_else(|| level.as_str());
    match resolved.to_ascii_lowercase().as_str() {
        "minimal" => "minimal",
        "low" => "low",
        "medium" => "medium",
        "xhigh" => "xhigh",
        _ => "high",
    }
}

fn to_google_thinking_level(level: &str) -> &'static str {
    match level {
        "minimal" => "MINIMAL",
        "low" => "LOW",
        "medium" => "MEDIUM",
        "xhigh" => "XHIGH",
        _ => "HIGH",
    }
}

fn google_thinking_budget(
    lower_id: &str,
    resolved_level: &str,
    custom_budgets: Option<pi_core::ThinkingBudgets>,
) -> i64 {
    let budget_level = match resolved_level {
        "minimal" => ThinkingLevel::Minimal,
        "low" => ThinkingLevel::Low,
        "medium" => ThinkingLevel::Medium,
        _ => ThinkingLevel::High,
    };
    if let Some(custom) = custom_budgets
        .and_then(|budgets| budgets.for_level(budget_level))
        .and_then(|budget| i64::try_from(budget).ok())
    {
        return custom;
    }
    match budget_level {
        ThinkingLevel::Minimal if lower_id.contains("2.5-flash-lite") => 512,
        ThinkingLevel::Minimal
            if lower_id.contains("2.5-pro") || lower_id.contains("2.5-flash") =>
        {
            128
        }
        ThinkingLevel::Low if lower_id.contains("2.5-") => 2_048,
        ThinkingLevel::Medium if lower_id.contains("2.5-") => 8_192,
        ThinkingLevel::High if lower_id.contains("2.5-pro") => 32_768,
        ThinkingLevel::High if lower_id.contains("2.5-flash") => 24_576,
        _ => -1,
    }
}

fn requires_tool_call_id(id: &str) -> bool {
    id.starts_with("claude-")
        || id.starts_with("gpt-oss-")
        || gemini_major_version(id).is_some_and(|major| major >= 3)
}

fn supports_multimodal_function_response(id: &str) -> bool {
    gemini_major_version(id).is_none_or(|major| major >= 3)
}

fn gemini_major_version(id: &str) -> Option<u64> {
    let lower = id.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(pos) = rest.find("gemini-") {
        let after = &rest[pos + "gemini-".len()..];
        let after = after.strip_prefix("live-").unwrap_or(after);
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty()
            && let Ok(major) = digits.parse::<u64>()
        {
            return Some(major);
        }
        rest = after;
    }
    None
}

fn usable_google_signature(same_model: bool, signature: Option<&str>) -> Option<&str> {
    signature.filter(|signature| {
        same_model
            && !signature.is_empty()
            && signature.len() % 4 == 0
            && signature.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'_' | b'-' | b'=')
            })
    })
}

fn google_endpoint(base_url: &str, model: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if base.contains(":streamGenerateContent") {
        if base.contains('?') {
            base.to_string()
        } else {
            format!("{base}?alt=sse")
        }
    } else {
        format!("{base}/models/{model}:streamGenerateContent?alt=sse")
    }
}

fn normalized_tool_id(id: &str) -> String {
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

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn map_transport_error(error: TransportError) -> ProviderError {
    error.into_provider_error()
}

fn rewrite_const_as_enum(schema: &mut Value) {
    rewrite_schema_const(schema, false);
}

fn rewrite_schema_const(schema: &mut Value, name_map: bool) {
    match schema {
        Value::Array(items) => {
            for item in items {
                rewrite_schema_const(item, false);
            }
        }
        Value::Object(object) => {
            for (key, value) in object.iter_mut() {
                if name_map
                    || matches!(
                        key.as_str(),
                        "additionalProperties"
                            | "unevaluatedProperties"
                            | "propertyNames"
                            | "items"
                            | "prefixItems"
                            | "additionalItems"
                            | "unevaluatedItems"
                            | "contains"
                            | "allOf"
                            | "anyOf"
                            | "oneOf"
                            | "not"
                            | "if"
                            | "then"
                            | "else"
                            | "contentSchema"
                    )
                {
                    rewrite_schema_const(value, false);
                } else if matches!(
                    key.as_str(),
                    "properties"
                        | "patternProperties"
                        | "$defs"
                        | "definitions"
                        | "dependentSchemas"
                        | "dependencies"
                ) {
                    rewrite_schema_const(value, true);
                }
            }
            if !name_map
                && !object.contains_key("enum")
                && object
                    .get("const")
                    .is_some_and(|value| value.is_string() || value.is_number())
            {
                let value = object.remove("const").expect("checked const");
                object.insert("enum".into(), json!([value]));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use futures::{StreamExt, stream};
    use pi_core::{AbortHandle, AnyModelSpec, ModelId, ModelSpec, UserMessage};
    use pi_provider::{CredentialKind, CredentialSource, ProviderCredential};
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    fn raw(value: Value) -> Arc<serde_json::value::RawValue> {
        pi_core::json::parse_raw_value(&serde_json::to_vec(&value).unwrap()).unwrap()
    }

    #[derive(Default)]
    struct RotatingSource {
        value: Mutex<Option<ProviderCredential>>,
        checks: AtomicUsize,
        resolves: AtomicUsize,
    }

    #[async_trait]
    impl CredentialSource for RotatingSource {
        async fn check(
            &self,
            _: &AbortSignal,
        ) -> Result<Option<ProviderCredential>, ProviderError> {
            self.checks.fetch_add(1, Ordering::SeqCst);
            Ok(self.value.lock().unwrap().clone())
        }

        async fn resolve(
            &self,
            _: &AbortSignal,
        ) -> Result<Option<ProviderCredential>, ProviderError> {
            self.resolves.fetch_add(1, Ordering::SeqCst);
            Ok(self.value.lock().unwrap().clone())
        }
    }

    #[derive(Default)]
    struct NoRequestTransport(AtomicUsize);

    #[async_trait]
    impl HttpTransport for NoRequestTransport {
        async fn post_json(
            &self,
            _: &str,
            _: &BTreeMap<String, String>,
            _: &std::sync::Arc<serde_json::value::RawValue>,
            _: AbortSignal,
        ) -> Result<pi_provider::HttpResponse, TransportError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(TransportError::Request("unexpected request".into()))
        }
    }

    fn request() -> ProviderRequest {
        let mut model = ModelSpec::new(
            "google",
            "gemini-3-pro",
            "Gemini 3 Pro",
            GOOGLE_GENERATIVE_AI_API,
        );
        model.reasoning = true;
        ProviderRequest {
            model: ModelId::new("gemini-3-pro"),
            model_spec: Some(model),
            system_prompt: "system".to_string(),
            messages: vec![Message::User(UserMessage::text("hello", 0))],
            tools: Vec::new(),
            thinking_level: ThinkingLevel::High,
            thinking_budgets: None,
            max_output_tokens: Some(123),
            cache_retention: None,
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: None,
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        }
    }

    #[test]
    fn strict_tools_require_gemini_three_and_rewrite_only_schema_constants() {
        let mut request = request();
        request.tools = vec![pi_core::ToolSpec {
            name: "select".into(),
            label: String::new(),
            description: String::new(),
            parameters: raw(
                json!({"type":"object","properties":{"const":{"type":"string","const":"literal"},"enabled":{"type":"boolean","const":true}},"required":["const"],"examples":[{"const":"data"}]}),
            ),
            output_schema: None,
            constrained_sampling: Some(pi_core::ConstrainedSampling::JsonSchema {
                strict: pi_core::ToolSchemaStrict::Prefer,
            }),
            execution_mode: pi_core::ToolExecutionMode::Parallel,
            prompt_snippet: None,
            prompt_guidelines: vec![],
        }];
        let body = request_body(&request).unwrap();
        assert_eq!(
            body["toolConfig"]["functionCallingConfig"]["mode"],
            "VALIDATED"
        );
        let schema = &body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"];
        assert_eq!(schema["properties"]["const"]["enum"], json!(["literal"]));
        assert_eq!(schema["properties"]["enabled"]["anyOf"][0]["const"], true);
        assert_eq!(schema["examples"][0]["const"], "data");
        request.model = "gemini-2.5-pro".into();
        assert!(request_body(&request).unwrap().get("toolConfig").is_none());
        request.tools[0].constrained_sampling = Some(pi_core::ConstrainedSampling::JsonSchema {
            strict: pi_core::ToolSchemaStrict::Require,
        });
        assert!(request_body(&request).is_err());
        request.model = "gemini-live-3-pro".into();
        assert!(request_body(&request).is_ok());
    }

    #[test]
    fn builds_google_ai_studio_payload_and_endpoint() {
        let body = request_body(&request()).unwrap();
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "system");
        assert_eq!(body["contents"][0]["parts"][0]["text"], "hello");
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 123);
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "HIGH"
        );
        assert_eq!(
            google_endpoint(
                "https://generativelanguage.googleapis.com/v1beta",
                "gemini-3-pro"
            ),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse"
        );
    }

    #[test]
    fn builtin_catalog_contains_current_gemini_models() {
        let models = google_models();
        assert_eq!(models.len(), 24);
        let pro = models
            .iter()
            .find(|model| model.id == ModelId::new("gemini-3.1-pro-preview"))
            .unwrap();

        assert_eq!(pro.provider, ProviderId::new("google"));
        assert_eq!(pro.api, GOOGLE_GENERATIVE_AI_API);
        assert_eq!(pro.base_url.as_deref(), Some(GOOGLE_BASE_URL));
        assert_eq!(pro.context_window, 1_048_576);
        assert_eq!(pro.max_tokens, 65_536);
        assert_eq!(pro.cost.input, 2.0);
        assert_eq!(pro.cost.output, 12.0);
        assert_eq!(pro.cost.cache_read, 0.2);
        assert_eq!(pro.thinking_level_map["high"].as_deref(), Some("high"));
        assert!(
            models
                .iter()
                .any(|model| model.id == ModelId::new("gemini-3.6-flash"))
        );
    }

    #[test]
    fn builtin_plugin_availability_tracks_api_key_configuration() {
        let missing = GooglePlugin::new(None).unwrap();
        let configured = GooglePlugin::new(Some("gemini-test-key".to_string())).unwrap();

        assert!(matches!(
            missing.provider.availability(),
            ProviderAvailability::MissingCredentials
        ));
        assert!(matches!(
            configured.provider.availability(),
            ProviderAvailability::Available
        ));
    }

    #[tokio::test]
    async fn availability_rechecks_google_credentials_without_requests() {
        let source = Arc::new(RotatingSource::default());
        let transport = Arc::new(NoRequestTransport::default());
        let plugin = GooglePlugin::new_with_transport(None, transport.clone())
            .unwrap()
            .with_credential_source(source.clone(), transport.clone());
        let models = vec![AnyModelSpec::Chat(google_models().remove(0))];

        for (credential, expected) in [
            (None, 0),
            (
                Some(ProviderCredential {
                    secret: "present".into(),
                    kind: CredentialKind::ApiKey,
                    metadata: BTreeMap::new(),
                }),
                1,
            ),
            (None, 0),
        ] {
            *source.value.lock().unwrap() = credential;
            let (_, signal) = AbortHandle::new();
            assert_eq!(
                plugin
                    .provider
                    .filter_available_models(models.clone(), signal)
                    .await
                    .unwrap()
                    .len(),
                expected
            );
        }

        assert_eq!(source.checks.load(Ordering::SeqCst), 3);
        assert_eq!(source.resolves.load(Ordering::SeqCst), 0);
        assert_eq!(transport.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn stream_state_preserves_response_identity_and_raw_finish_reason() {
        let mut state = GoogleStreamState::new(&ModelId::new("requested-model"), "Google");
        let events = state
            .consume(
                r#"{"responseId":"response-1","modelVersion":"resolved-model","candidates":[{"finishReason":"MAX_TOKENS"}]}"#,
            )
            .unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Metadata { patch }
                if patch.response_id.as_deref() == Some("response-1")
                    && patch.response_model.as_deref() == Some("resolved-model")
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Metadata { patch }
                if patch.raw_stop_reason.as_deref() == Some("MAX_TOKENS")
        )));
    }

    #[tokio::test]
    async fn google_conformance_thinking_signatures_trailing_usage_and_errors() {
        // Gemini 4 & prefixed Gemini 3 + XHIGH + compat.supportsStrictMode + URL-safe base64
        let mut model = ModelSpec::new(
            "google",
            "vendor-gemini-4-argon",
            "Gemini 4",
            GOOGLE_GENERATIVE_AI_API,
        );
        model.reasoning = true;
        model
            .thinking_level_map
            .insert("xhigh".into(), Some("xhigh".into()));
        let mut req = request();
        req.model = model.id.clone();
        req.model_spec = Some(model.clone());
        req.thinking_level = ThinkingLevel::XHigh;
        let body = request_body(&req).unwrap();
        assert_eq!(
            body["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingLevel": "XHIGH"})
        );
        // Disabled thinking omits includeThoughts
        req.thinking_level = ThinkingLevel::Off;
        let disabled = request_body(&req).unwrap();
        assert_eq!(
            disabled["generationConfig"]["thinkingConfig"],
            json!({"thinkingBudget": 0})
        );
        // URL-safe base64 signature is accepted
        assert_eq!(usable_google_signature(true, Some("ab-_")), Some("ab-_"));

        // Trailing usage chunk AFTER finishReason is captured before Done!
        let chunks = vec![
            Ok(b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\",\"thoughtSignature\":\"ab-_\"}]},\"finishReason\":\"STOP\"}]}\n\n".to_vec()),
            Ok(b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\",\"thoughtSignature\":\"\"}]}}],\"usageMetadata\":{\"promptTokenCount\":12,\"cachedContentTokenCount\":4,\"candidatesTokenCount\":5,\"thoughtsTokenCount\":2,\"totalTokenCount\":19}}\n\n".to_vec()),
        ];
        let events = google_stream(
            ProviderId::new("google"),
            ModelId::new("gemini-4-argon"),
            Box::pin(stream::iter(chunks)),
            AbortHandle::new().1,
        )
        .collect::<Vec<_>>()
        .await;
        assert!(events.iter().any(|ev| matches!(
            ev,
            Ok(StreamEvent::TextEnd { text_signature: Some(sig), .. }) if sig == "ab-_"
        )));
        assert!(events.iter().any(|ev| matches!(
            ev,
            Ok(StreamEvent::Done { reason: StopReason::Stop, usage })
                if usage.input == 8 && usage.cache_read == 4 && usage.output == 7
        )));

        // SAFETY finishReason surfaces an error at EOF
        let safety = google_stream(
            ProviderId::new("google"),
            ModelId::new("gemini"),
            Box::pin(stream::iter([Ok(
                b"data: {\"candidates\":[{\"finishReason\":\"SAFETY\"}]}\n\n".to_vec(),
            )])),
            AbortHandle::new().1,
        )
        .collect::<Vec<_>>()
        .await;
        assert!(
            safety
                .iter()
                .any(|ev| matches!(ev, Err(ProviderError::Failure(msg)) if msg.contains("SAFETY")))
        );

        // promptFeedback.blockReason surfaces an error when no finishReason arrives
        let blocked = google_stream(
            ProviderId::new("google"),
            ModelId::new("gemini"),
            Box::pin(stream::iter([Ok(
                b"data: {\"promptFeedback\":{\"blockReason\":\"PROHIBITED_CONTENT\",\"blockReasonMessage\":\"policy\"}}\n\n".to_vec(),
            )])),
            AbortHandle::new().1,
        )
        .collect::<Vec<_>>()
        .await;
        assert!(blocked.iter().any(|ev| matches!(ev, Err(ProviderError::Failure(msg)) if msg.contains("PROHIBITED_CONTENT"))));

        // CONTINUATION maps to StopReason::Length
        let cont = google_stream(
            ProviderId::new("google"),
            ModelId::new("gemini"),
            Box::pin(stream::iter([Ok(
                b"data: {\"candidates\":[{\"finishReason\":\"CONTINUATION\"}]}\n\n".to_vec(),
            )])),
            AbortHandle::new().1,
        )
        .collect::<Vec<_>>()
        .await;
        assert!(cont.iter().any(|ev| matches!(
            ev,
            Ok(StreamEvent::Done {
                reason: StopReason::Length,
                ..
            })
        )));
    }

    #[tokio::test]
    async fn adapts_google_sse_text_and_usage() {
        let body: HttpBodyStream = Box::pin(stream::iter([Ok(
            b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"cachedContentTokenCount\":2,\"candidatesTokenCount\":1,\"totalTokenCount\":6}}\n\n"
                .to_vec(),
        )]));
        let (_, signal) = AbortHandle::new();
        let events = google_stream(
            ProviderId::new("google"),
            ModelId::new("gemini"),
            body,
            signal,
        )
        .collect::<Vec<_>>()
        .await;

        assert!(events.iter().any(
            |event| matches!(event, Ok(StreamEvent::TextDelta { delta, .. }) if delta == "hi")
        ));
        assert!(events.iter().any(|event| matches!(
            event,
            Ok(StreamEvent::Done { usage, .. }) if usage.input == 3 && usage.cache_read == 2
        )));
    }
}
