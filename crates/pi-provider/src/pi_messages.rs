//! Pi's native `pi-messages` streaming HTTP/SSE protocol.
//!
//! Sends `{ model, context, options }` via `POST <baseUrl>/messages` and decodes
//! SSE frames containing serialized assistant-message events (`start`,
//! `text_*`, `thinking_*`, `toolcall_*`, `done`, `error`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_stream::try_stream;
use async_trait::async_trait;
use futures::StreamExt;
use pi_core::{
    AbortSignal, ContentBlock, ContentMetadata, Message, ProviderId, ResponseMetadata,
    ResponseMetadataPatch, StopReason, StreamEvent, SystemMessage, TextContent, ThinkingLevel,
    ToolCallId, ToolDeclaration, Usage,
};
use pi_plugin::{
    CacheRetention, Provider, ProviderAvailability, ProviderCallContext, ProviderError,
    ProviderRequest, ProviderStream,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use crate::{
    HttpTransport, ReqwestTransport, SseDecoder, insert_header, post_json_with_provider_hooks,
    read_error_response,
};

pub const PI_MESSAGES_API: &str = "pi-messages";

#[derive(Debug, Clone)]
pub struct PiMessagesConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub provider_id: ProviderId,
    pub provider_name: String,
    pub headers: BTreeMap<String, String>,
    pub default_cache_retention: Option<CacheRetention>,
}

impl PiMessagesConfig {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: Some(api_key.into()),
            provider_id: ProviderId::new("radius"),
            provider_name: "Radius".to_string(),
            headers: BTreeMap::new(),
            default_cache_retention: None,
        }
    }

    pub fn without_api_key(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: None,
            provider_id: ProviderId::new("radius"),
            provider_name: "Radius".to_string(),
            headers: BTreeMap::new(),
            default_cache_retention: None,
        }
    }

    pub fn provider_id(mut self, provider_id: impl Into<ProviderId>) -> Self {
        self.provider_id = provider_id.into();
        self
    }

    pub fn provider_name(mut self, provider_name: impl Into<String>) -> Self {
        self.provider_name = provider_name.into();
        self
    }

    pub fn default_cache_retention(mut self, retention: Option<CacheRetention>) -> Self {
        self.default_cache_retention = retention;
        self
    }
}

pub struct PiMessagesProvider {
    config: PiMessagesConfig,
    transport: Arc<dyn HttpTransport>,
}

impl PiMessagesProvider {
    pub fn new(config: PiMessagesConfig) -> Result<Self, ProviderError> {
        Self::with_transport(config, Arc::new(ReqwestTransport::new()))
    }

    pub fn with_transport(
        config: PiMessagesConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        if config.base_url.trim().is_empty() {
            return Err(ProviderError::Protocol(format!(
                "provider {} requires a non-empty baseUrl for pi-messages",
                config.provider_id
            )));
        }
        Ok(Self { config, transport })
    }
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as i64)
}

fn build_transcript_context(request: &ProviderRequest) -> Value {
    let tools = request
        .tools
        .iter()
        .map(ToolDeclaration::from)
        .collect::<Vec<_>>();
    let mut messages = Vec::with_capacity(request.messages.len() + 1);
    if !request.system_prompt.is_empty() || !tools.is_empty() {
        let content = if request.system_prompt.is_empty() {
            Vec::new()
        } else {
            vec![ContentBlock::Text(TextContent::new(
                request.system_prompt.clone(),
            ))]
        };
        messages.push(Message::System(SystemMessage {
            content,
            sections: Vec::new(),
            tools_added: (!tools.is_empty()).then_some(tools),
            tools_removed: None,
            timestamp_ms: 0,
        }));
    }
    messages.extend(
        request
            .messages
            .iter()
            .cloned()
            .map(Message::into_provider_message),
    );
    json!({ "messages": messages })
}

fn build_options(
    request: &ProviderRequest,
    default_cache_retention: Option<CacheRetention>,
) -> Map<String, Value> {
    let mut options = Map::new();
    if let Some(temperature) = request.sampling_params.get("temperature")
        && let Ok(parsed) = serde_json::from_str::<Value>(temperature.get())
    {
        options.insert("temperature".to_string(), parsed);
    }
    if let Some(max_tokens) = request.max_output_tokens {
        options.insert("maxTokens".to_string(), json!(max_tokens));
    }
    if request.thinking_level != ThinkingLevel::Off
        && request
            .model_spec
            .as_ref()
            .is_none_or(|model| model.reasoning)
    {
        let clamped = request
            .model_spec
            .as_ref()
            .map_or(request.thinking_level, |model| {
                model.clamp_thinking_level(request.thinking_level)
            });
        if clamped != ThinkingLevel::Off {
            options.insert("reasoning".to_string(), json!(clamped));
        }
    }
    let cache_retention = match request.cache_retention.or(default_cache_retention) {
        Some(CacheRetention::None) => Some("none"),
        Some(CacheRetention::Short) => Some("short"),
        Some(CacheRetention::Long) => Some("long"),
        None => None,
    };
    if let Some(retention) = cache_retention {
        options.insert("cacheRetention".to_string(), json!(retention));
    }
    if let Some(session_id) = &request.session_id {
        options.insert("sessionId".to_string(), json!(session_id));
    }
    if let Some(tool_choice) = request
        .sampling_params
        .get("toolChoice")
        .or_else(|| request.sampling_params.get("tool_choice"))
        && let Ok(parsed) = serde_json::from_str::<Value>(tool_choice.get())
    {
        options.insert("toolChoice".to_string(), parsed);
    }
    options
}

fn format_error_response(status: u16, body: &str) -> String {
    #[derive(Deserialize)]
    struct Envelope {
        error: Option<ErrorDetail>,
    }
    #[derive(Deserialize)]
    struct ErrorDetail {
        message: Option<String>,
        code: Option<String>,
    }
    let parsed = serde_json::from_str::<Envelope>(body).ok();
    let detail = parsed.and_then(|envelope| envelope.error);
    let suffix = detail
        .as_ref()
        .and_then(|error| error.message.as_deref())
        .unwrap_or(body);
    let code_suffix = detail
        .as_ref()
        .and_then(|error| error.code.as_deref())
        .map_or_else(String::new, |code| format!(" ({code})"));
    format!("HTTP {status}: {suffix}{code_suffix}")
}

fn validate_content_index(
    event_type: &str,
    raw: Option<&Value>,
    blocks_has_deltas: &[bool],
) -> Result<usize, ProviderError> {
    let Some(index) = raw.and_then(Value::as_u64) else {
        return Err(ProviderError::Protocol(format!(
            "Invalid contentIndex {raw:?} in pi-messages {event_type} event"
        )));
    };
    let index = usize::try_from(index).map_err(|_| {
        ProviderError::Protocol(format!(
            "Invalid contentIndex {index} in pi-messages {event_type} event"
        ))
    })?;
    let is_start = event_type.ends_with("_start");
    let valid = if is_start {
        index <= blocks_has_deltas.len()
    } else {
        index < blocks_has_deltas.len()
    };
    if !valid {
        return Err(ProviderError::Protocol(format!(
            "Invalid contentIndex {index} in pi-messages {event_type} event"
        )));
    }
    Ok(index)
}

fn parse_stop_reason(reason: Option<&str>) -> StopReason {
    match reason {
        Some("length") => StopReason::Length,
        Some("toolUse") => StopReason::ToolUse,
        Some("aborted") => StopReason::Aborted,
        Some("error") => StopReason::Error,
        _ => StopReason::Stop,
    }
}

fn rewrite_diagnostic(rewrite: Option<&Value>) -> Option<Vec<Arc<RawValue>>> {
    let rewrite = rewrite.filter(|value| value.is_object())?;
    let payload = json!({
        "type": "pi_messages_rewrite",
        "timestamp": unix_ms(),
        "details": rewrite,
    });
    let raw = serde_json::value::to_raw_value(&payload).ok()?;
    Some(vec![Arc::from(raw)])
}

#[async_trait]
impl Provider for PiMessagesProvider {
    fn id(&self) -> ProviderId {
        self.config.provider_id.clone()
    }

    fn name(&self) -> String {
        self.config.provider_name.clone()
    }

    fn availability(&self) -> ProviderAvailability {
        let has_key = self
            .config
            .api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty())
            || self
                .config
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("authorization"));
        if has_key {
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
        if signal.is_aborted() {
            return Err(ProviderError::Aborted);
        }

        let mut headers = BTreeMap::new();
        insert_header(&mut headers, "Accept", "text/event-stream");
        insert_header(&mut headers, "Content-Type", "application/json");
        if let Some(api_key) = self
            .config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
        {
            insert_header(&mut headers, "Authorization", format!("Bearer {api_key}"));
        }
        for (name, value) in &self.config.headers {
            insert_header(&mut headers, name.clone(), value.clone());
        }
        for (name, value) in &request.headers {
            insert_header(&mut headers, name.clone(), value.clone());
        }
        if !headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("authorization"))
        {
            return Err(ProviderError::Failure(format!(
                "No API key provided for provider \"{}\"",
                self.config.provider_id
            )));
        }

        let base_url = request
            .model_spec
            .as_ref()
            .and_then(|model| model.base_url.as_deref())
            .unwrap_or(&self.config.base_url)
            .trim_end_matches('/');
        let debug = request
            .sampling_params
            .get("debug")
            .is_some_and(|value| value.get().trim() == "true");
        let url = if debug {
            let separator = if base_url.contains('?') { '&' } else { '?' };
            format!("{base_url}/messages{separator}debug=1")
        } else {
            format!("{base_url}/messages")
        };

        let payload = json!({
            "model": request.model,
            "context": build_transcript_context(&request),
            "options": build_options(&request, self.config.default_cache_retention),
        });
        let raw_payload: Arc<RawValue> = Arc::from(
            serde_json::value::to_raw_value(&payload)
                .map_err(|error| ProviderError::Protocol(error.to_string()))?,
        );
        let raw_payload = context
            .before_provider_request(&signal, raw_payload)
            .await?;

        let response = post_json_with_provider_hooks(
            self.transport.as_ref(),
            &context,
            &url,
            headers,
            &raw_payload,
            signal.clone(),
        )
        .await
        .map_err(crate::TransportError::into_provider_error)?;

        if !(200..300).contains(&response.status) {
            let status = response.status;
            let body = read_error_response(response)
                .await
                .map_err(crate::TransportError::into_provider_error)?;
            return Err(ProviderError::Failure(format_error_response(status, &body)));
        }

        let provider_id = self.config.provider_id.clone();
        let model_id = request.model.clone();
        let mut body = response.body;

        let stream = try_stream! {
            let mut decoder = SseDecoder::new();
            let mut started = false;
            let mut blocks_has_deltas: Vec<bool> = Vec::new();

            let make_start = || StreamEvent::Start {
                metadata: ResponseMetadata::new(
                    provider_id.clone(),
                    model_id.clone(),
                    PI_MESSAGES_API,
                    unix_ms(),
                ),
            };

            loop {
                let next_chunk = tokio::select! {
                    biased;
                    _ = signal.wait() => Some(Err(crate::TransportError::Aborted)),
                    chunk = body.next() => chunk,
                };

                let is_eof = next_chunk.is_none();
                let events = match next_chunk {
                    Some(Ok(bytes)) => decoder
                        .push(&bytes)
                        .map_err(|error| ProviderError::Protocol(error.to_string()))?,
                    Some(Err(error)) => Err(error.into_provider_error())?,
                    None => decoder
                        .finish()
                        .map(|opt| opt.into_iter().collect())
                        .map_err(|error| ProviderError::Protocol(error.to_string()))?,
                };

                for sse in events {
                    let text = sse.data.trim();
                    if text.is_empty() || text == "[DONE]" {
                        continue;
                    }
                    let parsed: Value = serde_json::from_str(text).map_err(|error| {
                        ProviderError::Protocol(format!("invalid pi-messages JSON event: {error}"))
                    })?;
                    if parsed.is_null() {
                        continue;
                    }
                    let Some(event_type) = parsed.get("type").and_then(Value::as_str) else {
                        Err(ProviderError::Protocol(
                            "pi-messages event is missing string type".to_string(),
                        ))?;
                        unreachable!()
                    };

                    if !started {
                        started = true;
                        yield make_start();
                    }

                    match event_type {
                        "start" => {}
                        "text_start" | "thinking_start" => {
                            let index = validate_content_index(
                                event_type,
                                parsed.get("contentIndex"),
                                &blocks_has_deltas,
                            )?;
                            if index == blocks_has_deltas.len() {
                                blocks_has_deltas.push(false);
                            } else {
                                blocks_has_deltas[index] = false;
                            }
                            if event_type == "text_start" {
                                yield StreamEvent::TextStart {
                                    content_index: index,
                                };
                            } else {
                                yield StreamEvent::ThinkingStart {
                                    content_index: index,
                                };
                            }
                        }
                        "text_delta" => {
                            let index = validate_content_index(
                                event_type,
                                parsed.get("contentIndex"),
                                &blocks_has_deltas,
                            )?;
                            let delta = parsed
                                .get("delta")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            blocks_has_deltas[index] = true;
                            yield StreamEvent::TextDelta {
                                content_index: index,
                                delta,
                            };
                        }
                        "text_end" => {
                            let index = validate_content_index(
                                event_type,
                                parsed.get("contentIndex"),
                                &blocks_has_deltas,
                            )?;
                            if !blocks_has_deltas[index]
                                && let Some(content) = parsed
                                    .get("content")
                                    .and_then(Value::as_str)
                                    .filter(|content| !content.is_empty())
                            {
                                yield StreamEvent::TextDelta {
                                    content_index: index,
                                    delta: content.to_owned(),
                                };
                            }
                            let text_signature = parsed
                                .get("contentSignature")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            yield StreamEvent::TextEnd {
                                content_index: index,
                                text_signature,
                            };
                        }
                        "thinking_delta" => {
                            let index = validate_content_index(
                                event_type,
                                parsed.get("contentIndex"),
                                &blocks_has_deltas,
                            )?;
                            let delta = parsed
                                .get("delta")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            blocks_has_deltas[index] = true;
                            yield StreamEvent::ThinkingDelta {
                                content_index: index,
                                delta,
                            };
                        }
                        "thinking_end" => {
                            let index = validate_content_index(
                                event_type,
                                parsed.get("contentIndex"),
                                &blocks_has_deltas,
                            )?;
                            if !blocks_has_deltas[index]
                                && let Some(content) = parsed
                                    .get("content")
                                    .and_then(Value::as_str)
                                    .filter(|content| !content.is_empty())
                            {
                                yield StreamEvent::ThinkingDelta {
                                    content_index: index,
                                    delta: content.to_owned(),
                                };
                            }
                            if let Some(redacted) = parsed.get("redacted").and_then(Value::as_bool)
                            {
                                yield StreamEvent::ContentMetadata {
                                    content_index: index,
                                    metadata: ContentMetadata::Thinking {
                                        redacted: Some(redacted),
                                    },
                                };
                            }
                            let thinking_signature = parsed
                                .get("contentSignature")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            yield StreamEvent::ThinkingEnd {
                                content_index: index,
                                thinking_signature,
                            };
                        }
                        "toolcall_start" => {
                            let index = validate_content_index(
                                event_type,
                                parsed.get("contentIndex"),
                                &blocks_has_deltas,
                            )?;
                            if index == blocks_has_deltas.len() {
                                blocks_has_deltas.push(false);
                            } else {
                                blocks_has_deltas[index] = false;
                            }
                            let id = parsed
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let name = parsed
                                .get("toolName")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            yield StreamEvent::ToolCallStart {
                                content_index: index,
                                id: ToolCallId::new(id),
                                name,
                            };
                        }
                        "toolcall_delta" => {
                            let index = validate_content_index(
                                event_type,
                                parsed.get("contentIndex"),
                                &blocks_has_deltas,
                            )?;
                            let delta = parsed
                                .get("delta")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            blocks_has_deltas[index] = true;
                            yield StreamEvent::ToolCallDelta {
                                content_index: index,
                                arguments_delta: delta,
                            };
                        }
                        "toolcall_end" => {
                            let index = validate_content_index(
                                event_type,
                                parsed.get("contentIndex"),
                                &blocks_has_deltas,
                            )?;
                            if !blocks_has_deltas[index]
                                && let Some(arguments) =
                                    parsed.pointer("/toolCall/arguments").filter(|v| !v.is_null())
                                && let Ok(serialized) = serde_json::to_string(arguments)
                            {
                                yield StreamEvent::ToolCallDelta {
                                    content_index: index,
                                    arguments_delta: serialized,
                                };
                            }
                            let thought_signature = parsed
                                .pointer("/toolCall/thoughtSignature")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            yield StreamEvent::ToolCallEnd {
                                content_index: index,
                                thought_signature,
                            };
                        }
                        "done" => {
                            let reason =
                                parse_stop_reason(parsed.get("reason").and_then(Value::as_str));
                            let usage = parsed
                                .get("usage")
                                .cloned()
                                .and_then(|value| serde_json::from_value::<Usage>(value).ok())
                                .unwrap_or_default();
                            let response_id = parsed
                                .get("responseId")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let response_model = parsed
                                .get("responseModel")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let diagnostics = rewrite_diagnostic(parsed.get("rewrite"));
                            if response_id.is_some()
                                || response_model.is_some()
                                || diagnostics.is_some()
                            {
                                yield StreamEvent::Metadata {
                                    patch: ResponseMetadataPatch {
                                        usage: Some(usage.clone()),
                                        response_id,
                                        response_model,
                                        diagnostics,
                                        ..ResponseMetadataPatch::default()
                                    },
                                };
                            }
                            yield StreamEvent::Done { reason, usage };
                            return;
                        }
                        "error" => {
                            let reason = parsed.get("reason").and_then(Value::as_str);
                            if reason == Some("aborted") || signal.is_aborted() {
                                Err(ProviderError::Aborted)?;
                            }
                            let message = parsed
                                .get("errorMessage")
                                .and_then(Value::as_str)
                                .unwrap_or("pi-messages stream error")
                                .to_owned();
                            Err(ProviderError::Failure(message))?;
                        }
                        _ => {}
                    }
                }

                if is_eof {
                    break;
                }
            }

            Err(ProviderError::Protocol(format!(
                "{provider_id} stream ended without a terminal event"
            )))?;
        };

        Ok(Box::pin(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HttpResponse, TransportError};
    use futures::stream;
    use pi_core::{ModelId, UserMessage};
    use std::sync::Mutex;

    type RecordedRequest = (String, BTreeMap<String, String>, Value);

    struct MockTransport {
        status: u16,
        chunks: Vec<String>,
        recorded: Arc<Mutex<Vec<RecordedRequest>>>,
    }

    #[async_trait]
    impl HttpTransport for MockTransport {
        async fn post_json(
            &self,
            url: &str,
            headers: &BTreeMap<String, String>,
            body: &Arc<RawValue>,
            _signal: AbortSignal,
        ) -> Result<HttpResponse, TransportError> {
            let parsed: Value = serde_json::from_str(body.get()).unwrap();
            self.recorded
                .lock()
                .unwrap()
                .push((url.to_owned(), headers.clone(), parsed));
            let items = self
                .chunks
                .clone()
                .into_iter()
                .map(|chunk| Ok(chunk.into_bytes()));
            Ok(HttpResponse {
                status: self.status,
                content_type: Some("text/event-stream".to_owned()),
                headers: Vec::new(),
                body: Box::pin(stream::iter(items)),
            })
        }
    }

    #[tokio::test]
    async fn streams_text_and_tool_calls_skipping_null_events_and_projects_transcript_context() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let sse_events = [
            json!({ "type": "start" }),
            Value::Null,
            json!({ "type": "text_start", "contentIndex": 0 }),
            json!({ "type": "text_delta", "contentIndex": 0, "delta": "Hel" }),
            json!({ "type": "text_delta", "contentIndex": 0, "delta": "lo" }),
            json!({ "type": "text_end", "contentIndex": 0, "content": "Hello" }),
            json!({ "type": "toolcall_start", "contentIndex": 1, "id": "call_1", "toolName": "read" }),
            json!({ "type": "toolcall_delta", "contentIndex": 1, "delta": "{\"path\":\"a.txt\"}" }),
            json!({
                "type": "toolcall_end",
                "contentIndex": 1,
                "toolCall": { "type": "toolCall", "id": "call_1", "name": "read", "arguments": { "path": "a.txt" } }
            }),
            json!({
                "type": "done",
                "reason": "toolUse",
                "usage": {
                    "input": 10,
                    "output": 5,
                    "cacheRead": 0,
                    "cacheWrite": 0,
                    "totalTokens": 15,
                    "cost": { "input": 0.1, "output": 0.2, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.3 }
                },
                "responseId": "resp_1",
                "responseModel": "claude-opus-5-5",
                "rewrite": {
                    "policyId": "p1",
                    "policyVersion": 1,
                    "changed": true,
                    "tokenCountChange": -10,
                    "messageCountChange": 0,
                    "systemPromptChanged": false
                }
            }),
        ];
        let body = sse_events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>();
        let transport = Arc::new(MockTransport {
            status: 200,
            chunks: vec![body],
            recorded: recorded.clone(),
        });
        let provider = PiMessagesProvider::with_transport(
            PiMessagesConfig::new("https://radius.example/v1/", "test-key"),
            transport,
        )
        .unwrap();

        let mut request = ProviderRequest {
            model: ModelId::new("balanced"),
            model_spec: None,
            system_prompt: "Be concise.".into(),
            messages: vec![Message::User(UserMessage::text("Hello", 123))],
            tools: Vec::new(),
            thinking_level: ThinkingLevel::High,
            thinking_budgets: None,
            max_output_tokens: Some(100),
            cache_retention: Some(CacheRetention::Short),
            headers: BTreeMap::from([("x-custom".into(), "1".into())]),
            sampling_params: BTreeMap::from([(
                "debug".into(),
                Arc::from(serde_json::value::to_raw_value(&true).unwrap()),
            )]),
            session_id: Some("session-1".into()),
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        request.sampling_params.insert(
            "toolChoice".into(),
            Arc::from(serde_json::value::to_raw_value(&"auto").unwrap()),
        );

        let (_, signal) = pi_core::AbortHandle::new();
        let context =
            ProviderCallContext::without_plugins(ProviderId::new("radius"), "balanced".into());
        let events = provider
            .stream(request, context, signal)
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();

        assert!(matches!(events.first(), Some(StreamEvent::Start { .. })));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Metadata { patch }
                if patch.response_id.as_deref() == Some("resp_1")
                    && patch.response_model.as_deref() == Some("claude-opus-5-5")
                    && patch.diagnostics.as_ref().is_some_and(|d| d.len() == 1)
        )));
        assert!(matches!(
            events.last(),
            Some(StreamEvent::Done {
                reason: StopReason::ToolUse,
                ..
            })
        ));

        let calls = recorded.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "https://radius.example/v1/messages?debug=1");
        assert_eq!(calls[0].1.get("Authorization").unwrap(), "Bearer test-key");
        assert_eq!(calls[0].1.get("x-custom").unwrap(), "1");
        assert_eq!(calls[0].2["model"], "balanced");
        assert_eq!(calls[0].2["context"]["messages"][0]["role"], "system");
        assert_eq!(
            calls[0].2["context"]["messages"][0]["content"],
            "Be concise."
        );
        assert_eq!(calls[0].2["context"]["messages"][1]["role"], "user");
        assert_eq!(
            calls[0].2["options"],
            json!({
                "maxTokens": 100,
                "reasoning": "high",
                "cacheRetention": "short",
                "sessionId": "session-1",
                "toolChoice": "auto"
            })
        );
    }

    #[tokio::test]
    async fn rejects_out_of_bounds_content_index_and_formats_http_errors() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let error_transport = Arc::new(MockTransport {
            status: 401,
            chunks: vec![
                json!({ "error": { "message": "Token expired", "code": "unauthorized" } })
                    .to_string(),
            ],
            recorded: recorded.clone(),
        });
        let provider = PiMessagesProvider::with_transport(
            PiMessagesConfig::new("https://radius.example/v1", "stale"),
            error_transport,
        )
        .unwrap();
        let request = ProviderRequest {
            model: ModelId::new("balanced"),
            model_spec: None,
            system_prompt: String::new(),
            messages: vec![Message::User(UserMessage::text("Hi", 1))],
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
        let (_, signal) = pi_core::AbortHandle::new();
        let context =
            ProviderCallContext::without_plugins(ProviderId::new("radius"), "balanced".into());
        let err = match provider
            .stream(request.clone(), context.clone(), signal.clone())
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("expected HTTP 401 failure"),
        };
        assert!(err.to_string().contains("401"));
        assert!(err.to_string().contains("Token expired"));
        assert!(err.to_string().contains("unauthorized"));

        let bad_index_transport = Arc::new(MockTransport {
            status: 200,
            chunks: vec![format!(
                "data: {}\n\n",
                json!({ "type": "text_start", "contentIndex": 5 })
            )],
            recorded,
        });
        let bad_provider = PiMessagesProvider::with_transport(
            PiMessagesConfig::new("https://radius.example/v1", "test-key"),
            bad_index_transport,
        )
        .unwrap();
        let results = bad_provider
            .stream(request, context, signal)
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert!(results.iter().any(Result::is_err));
    }
}
