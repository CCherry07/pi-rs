#![forbid(unsafe_code)]

mod messages;
mod oauth;

pub use oauth::{OAuthCredential, OAuthStart, complete_oauth, refresh, start_oauth};

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use messages::{AnthropicMode, compatibility, request_body, stream as messages_stream};
use pi_core::{AbortSignal, ModelSpec, PluginId, ProviderId};
use pi_plugin::{
    Provider, ProviderAvailability, ProviderCallContext, ProviderError, ProviderPlugin,
    ProviderRegisterContext, ProviderRequest, ProviderStream,
};
use pi_provider::{
    HttpTransport, ReqwestTransport, TransportError, insert_header, post_json_with_provider_hooks,
    read_error_response,
};

pub use messages::{AnthropicFallbackModel, AnthropicMessagesCompat};

const PROVIDER_ID: &str = "anthropic";
pub const ANTHROPIC_MESSAGES_API: &str = "anthropic-messages";
const ENDPOINT: &str = "https://api.anthropic.com/v1/messages";

#[derive(Clone)]
enum AnthropicCredential {
    ApiKey(String),
    Bearer(String),
    ClaudeCodeOAuth(String),
}

#[derive(Debug, Clone)]
pub struct AnthropicCompatibleConfig {
    pub provider_id: ProviderId,
    pub base_url: String,
    pub api_key: Option<String>,
    pub headers: BTreeMap<String, String>,
}

impl AnthropicCompatibleConfig {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            provider_id: ProviderId::new("anthropic-compatible"),
            base_url: base_url.into(),
            api_key: Some(api_key.into()),
            headers: BTreeMap::new(),
        }
    }

    pub fn without_api_key(base_url: impl Into<String>) -> Self {
        Self {
            provider_id: ProviderId::new("anthropic-compatible"),
            base_url: base_url.into(),
            api_key: None,
            headers: BTreeMap::new(),
        }
    }

    pub fn provider_id(mut self, id: impl Into<ProviderId>) -> Self {
        self.provider_id = id.into();
        self
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }
}

/// Independent Anthropic provider plugin with Claude Code OAuth-token request shaping.
pub struct AnthropicPlugin {
    provider: Arc<dyn Provider>,
}

impl AnthropicPlugin {
    pub fn with_credential_source(
        mut self,
        source: Arc<dyn pi_provider::CredentialSource>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        self.provider = Arc::new(pi_provider::CredentialProvider::new(
            self.provider,
            source,
            move |value| {
                let credential = value.map(|value| match value.kind {
                    pi_provider::CredentialKind::OAuth => {
                        AnthropicCredential::ClaudeCodeOAuth(value.secret.clone())
                    }
                    pi_provider::CredentialKind::Bearer => {
                        AnthropicCredential::Bearer(value.secret.clone())
                    }
                    pi_provider::CredentialKind::ApiKey => {
                        AnthropicCredential::ApiKey(value.secret.clone())
                    }
                });
                Ok(Arc::new(AnthropicProvider::with_transport(
                    credential,
                    Arc::clone(&transport),
                )))
            },
        ));
        self
    }

    pub fn discover() -> Self {
        Self::from_stored(None)
    }

    pub fn from_stored(stored: Option<(&str, bool)>) -> Self {
        Self::from_stored_with_transport(stored, Arc::new(ReqwestTransport::new()))
    }

    pub fn from_stored_with_transport(
        stored: Option<(&str, bool)>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        let credential = env("ANTHROPIC_AUTH_TOKEN")
            .map(AnthropicCredential::Bearer)
            .or_else(|| env("ANTHROPIC_OAUTH_TOKEN").map(AnthropicCredential::ClaudeCodeOAuth))
            .or_else(|| env("ANTHROPIC_API_KEY").map(AnthropicCredential::ApiKey))
            .or_else(|| {
                stored.map(|(secret, oauth)| {
                    if oauth {
                        AnthropicCredential::ClaudeCodeOAuth(secret.to_string())
                    } else {
                        AnthropicCredential::ApiKey(secret.to_string())
                    }
                })
            });
        Self {
            provider: Arc::new(AnthropicProvider::with_transport(credential, transport)),
        }
    }

    pub fn new_isolated_with_transport(
        stored: Option<(&str, bool)>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        let credential = stored.map(|(secret, oauth)| {
            if oauth {
                AnthropicCredential::ClaudeCodeOAuth(secret.to_string())
            } else {
                AnthropicCredential::ApiKey(secret.to_string())
            }
        });
        Self {
            provider: Arc::new(AnthropicProvider::with_transport(credential, transport)),
        }
    }

    pub fn with_api_key(api_key: impl Into<String>) -> Self {
        Self::with_api_key_and_transport(api_key, Arc::new(ReqwestTransport::new()))
    }

    pub fn with_api_key_and_transport(
        api_key: impl Into<String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        Self {
            provider: Arc::new(AnthropicProvider::with_transport(
                Some(AnthropicCredential::ApiKey(api_key.into())),
                transport,
            )),
        }
    }
}

#[pi_plugin::provider_plugin]
impl ProviderPlugin for AnthropicPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("anthropic-provider")
    }

    fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_provider(self.provider.clone())?;
        for model in anthropic_models() {
            context.register_model(model)?;
        }
        Ok(())
    }
}

pub struct AnthropicProvider {
    credential: Option<AnthropicCredential>,
    transport: Arc<dyn HttpTransport>,
}

pub struct AnthropicCompatibleProvider {
    config: AnthropicCompatibleConfig,
    transport: Arc<dyn HttpTransport>,
}

impl AnthropicCompatibleProvider {
    pub fn new(config: AnthropicCompatibleConfig) -> Result<Self, ProviderError> {
        Self::with_transport(config, Arc::new(ReqwestTransport::new()))
    }

    pub fn with_transport(
        config: AnthropicCompatibleConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        validate_compatible_config(&config)?;
        Ok(Self { config, transport })
    }

    pub(crate) fn endpoint(&self) -> String {
        messages_endpoint(&self.config.base_url)
    }

    fn headers(&self, request: &ProviderRequest) -> BTreeMap<String, String> {
        let mut headers = self.config.headers.clone();
        insert_header(&mut headers, "Accept", "text/event-stream");
        insert_header(&mut headers, "Content-Type", "application/json");
        insert_header(&mut headers, "anthropic-version", "2023-06-01");
        if let Some(api_key) = &self.config.api_key {
            insert_header(&mut headers, "x-api-key", api_key);
        }
        apply_compat_headers(&mut headers, request);
        for (name, value) in &request.headers {
            insert_header(&mut headers, name, value);
        }
        headers
    }
}

impl AnthropicProvider {
    fn with_transport(
        credential: Option<AnthropicCredential>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        Self {
            credential,
            transport,
        }
    }

    fn is_oauth(&self) -> bool {
        matches!(
            self.credential,
            Some(AnthropicCredential::ClaudeCodeOAuth(_))
        )
    }

    fn headers(
        &self,
        request: &ProviderRequest,
    ) -> Result<BTreeMap<String, String>, ProviderError> {
        let credential = self.credential.as_ref().ok_or_else(|| {
            ProviderError::Failure(
                "Anthropic requires ANTHROPIC_API_KEY, ANTHROPIC_AUTH_TOKEN, or ANTHROPIC_OAUTH_TOKEN"
                    .to_string(),
            )
        })?;
        let mut headers = BTreeMap::from([
            ("Accept".to_string(), "text/event-stream".to_string()),
            ("Content-Type".to_string(), "application/json".to_string()),
            ("anthropic-version".to_string(), "2023-06-01".to_string()),
        ]);
        match credential {
            AnthropicCredential::ApiKey(key) => {
                headers.insert("x-api-key".to_string(), key.clone());
            }
            AnthropicCredential::Bearer(token) => {
                headers.insert("Authorization".to_string(), format!("Bearer {token}"));
            }
            AnthropicCredential::ClaudeCodeOAuth(token) => {
                headers.insert("Authorization".to_string(), format!("Bearer {token}"));
                headers.insert(
                    "anthropic-beta".to_string(),
                    "claude-code-20250219,oauth-2025-04-20,fine-grained-tool-streaming-2025-05-14,interleaved-thinking-2025-05-14".to_string(),
                );
                headers.insert("user-agent".to_string(), "claude-cli/2.1.75".to_string());
                headers.insert("x-app".to_string(), "cli".to_string());
                headers.insert(
                    "anthropic-dangerous-direct-browser-access".to_string(),
                    "true".to_string(),
                );
            }
        }
        apply_compat_headers(&mut headers, request);
        for (name, value) in &request.headers {
            insert_header(&mut headers, name, value);
        }
        Ok(headers)
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn id(&self) -> ProviderId {
        ProviderId::new(PROVIDER_ID)
    }

    fn availability(&self) -> ProviderAvailability {
        if self.credential.is_some() {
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
        let headers = self.headers(&request)?;
        let mode = if self.is_oauth() {
            AnthropicMode::ClaudeCode
        } else {
            AnthropicMode::Standard
        };
        let endpoint = request
            .model_spec
            .as_ref()
            .and_then(|model| model.base_url.as_deref())
            .map(messages_endpoint)
            .unwrap_or_else(|| ENDPOINT.to_string());
        stream_messages(
            &self.transport,
            ProviderId::new(PROVIDER_ID),
            &endpoint,
            headers,
            request.model.clone(),
            request,
            context,
            signal,
            mode,
        )
        .await
    }
}

fn messages_endpoint(base: &str) -> String {
    let base = base.trim();
    let suffix_start = [base.find('?'), base.find('#')]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(base.len());
    let (path, suffix) = base.split_at(suffix_start);
    let path = path.trim_end_matches('/');
    if path.ends_with("/messages") {
        format!("{path}{suffix}")
    } else if path.ends_with("/v1") {
        format!("{path}/messages{suffix}")
    } else {
        format!("{path}/v1/messages{suffix}")
    }
}

#[async_trait]
impl Provider for AnthropicCompatibleProvider {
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
            .map(messages_endpoint)
            .unwrap_or_else(|| self.endpoint());
        stream_messages(
            &self.transport,
            self.config.provider_id.clone(),
            &endpoint,
            headers,
            request.model.clone(),
            request,
            context,
            signal,
            AnthropicMode::Standard,
        )
        .await
    }
}

pub fn anthropic_models() -> Vec<ModelSpec> {
    serde_json::from_str(include_str!("data/anthropic.json")).expect("checked-in anthropic catalog")
}

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

#[allow(clippy::too_many_arguments)]
async fn stream_messages(
    transport: &Arc<dyn HttpTransport>,
    provider_id: ProviderId,
    endpoint: &str,
    headers: BTreeMap<String, String>,
    model: pi_core::ModelId,
    request: ProviderRequest,
    context: ProviderCallContext,
    signal: AbortSignal,
    mode: AnthropicMode,
) -> Result<ProviderStream, ProviderError> {
    let mut request = request;
    let mut disabled = pi_provider::has_exceeded_strict_tool_limits(request.session_id.as_deref());
    if disabled {
        pi_provider::disable_preferred_strict_tools(&mut request.tools);
    }
    let mut diagnostic = None;
    let response = loop {
        let body = request_body(&request, mode)?;
        let has_preferred = request
            .tools
            .iter()
            .filter(|tool| pi_provider::prefers_json_schema_sampling(tool))
            .any(|tool| {
                let name = messages::outbound_tool_name(&tool.name, mode);
                body["tools"].as_array().is_some_and(|tools| {
                    tools
                        .iter()
                        .any(|entry| entry["name"] == name && entry["strict"] == true)
                })
            });
        let payload = messages::raw_payload_adapter::build_request(
            serde_json::to_vec(&body).map_err(|error| {
                ProviderError::Failure(format!("failed to encode Anthropic request: {error}"))
            })?,
        )?;
        let payload = context.before_provider_request(&signal, payload).await?;
        let response = post_json_with_provider_hooks(
            transport.as_ref(),
            &context,
            endpoint,
            headers.clone(),
            &payload,
            signal.clone(),
        )
        .await
        .map_err(map_transport_error)?;
        if (200..300).contains(&response.status) {
            break response;
        }
        let status = response.status;
        let message = read_error_response(response)
            .await
            .map_err(map_transport_error)?;
        let invalid_request = message
            .split_once('\n')
            .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok())
            .is_some_and(|body| body["error"]["type"] == "invalid_request_error");
        if disabled
            || !has_preferred
            || signal.is_aborted()
            || status != 400
            || !invalid_request
            || !pi_provider::is_strict_tool_limit_error(&message)
        {
            return Err(ProviderError::Failure(message));
        }
        disabled = true;
        pi_provider::mark_strict_tool_limits_exceeded(request.session_id.as_deref());
        pi_provider::disable_preferred_strict_tools(&mut request.tools);
        let diagnostic_value = serde_json::json!({
            "type": "anthropic_strict_tools_fallback",
            "timestamp": pi_utils::time::unix_timestamp_ms(),
            "error": {"message": message},
            "details": {"reason": "strict_tool_limits_exceeded"}
        });
        diagnostic = Some(
            pi_core::json::parse_raw_value(
                &serde_json::to_vec(&diagnostic_value)
                    .expect("provider diagnostic JSON always serializes"),
            )
            .expect("serialized provider diagnostic is valid JSON"),
        );
    };
    if response
        .content_type
        .as_deref()
        .is_some_and(|value| !value.to_ascii_lowercase().contains("text/event-stream"))
    {
        return Err(ProviderError::Protocol(format!(
            "unexpected Content-Type {:?}; expected text/event-stream",
            response.content_type.as_deref().unwrap_or("<missing>")
        )));
    }
    Ok(pi_provider::with_provider_diagnostic(
        messages_stream(
            provider_id,
            model,
            ANTHROPIC_MESSAGES_API,
            response.body,
            signal,
            mode,
        ),
        diagnostic,
    ))
}

fn validate_compatible_config(config: &AnthropicCompatibleConfig) -> Result<(), ProviderError> {
    if config.base_url.trim().is_empty() {
        return Err(ProviderError::Failure(
            "base URL cannot be empty".to_string(),
        ));
    }
    if config
        .api_key
        .as_ref()
        .is_some_and(|key| key.contains(['\r', '\n']))
    {
        return Err(ProviderError::Failure("invalid API key".to_string()));
    }
    Ok(())
}

fn apply_compat_headers(headers: &mut BTreeMap<String, String>, request: &ProviderRequest) {
    let compat = compatibility(request);
    if !request.tools.is_empty() && !compat.supports_eager_tool_input_streaming {
        let beta = "fine-grained-tool-streaming-2025-05-14";
        let current = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("anthropic-beta"))
            .map(|(_, value)| value.as_str())
            .unwrap_or_default();
        if !current.split(',').any(|value| value.trim() == beta) {
            let value = if current.is_empty() {
                beta.to_string()
            } else {
                format!("{current},{beta}")
            };
            insert_header(headers, "anthropic-beta", &value);
        }
    }
    if request.cache_retention != Some(pi_plugin::CacheRetention::None)
        && compat.send_session_affinity_headers
        && let Some(session_id) = &request.session_id
    {
        insert_header(headers, "x-session-affinity", session_id);
    }
}

fn map_transport_error(error: TransportError) -> ProviderError {
    error.into_provider_error()
}

#[cfg(test)]
mod tests {
    use pi_core::ModelInput;
    use std::sync::Mutex;

    use super::*;
    use pi_core::{AbortHandle, ModelId, ThinkingLevel};
    use pi_provider::{HttpResponse, TransportError};
    use serde_json::Value;

    fn raw(value: &impl serde::Serialize) -> Arc<serde_json::value::RawValue> {
        pi_core::json::parse_raw_value(&serde_json::to_vec(value).unwrap()).unwrap()
    }

    fn value(raw: &serde_json::value::RawValue) -> Value {
        serde_json::from_str(raw.get()).unwrap()
    }

    #[derive(Default)]
    struct CapturedRequest {
        url: String,
        headers: BTreeMap<String, String>,
        body: Option<Value>,
    }

    #[derive(Default)]
    struct CapturingTransport {
        request: Mutex<CapturedRequest>,
    }

    #[async_trait]
    impl HttpTransport for CapturingTransport {
        async fn post_json(
            &self,
            url: &str,
            headers: &BTreeMap<String, String>,
            body: &std::sync::Arc<serde_json::value::RawValue>,
            _signal: AbortSignal,
        ) -> Result<HttpResponse, TransportError> {
            *self
                .request
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = CapturedRequest {
                url: url.to_string(),
                headers: headers.clone(),
                body: Some(serde_json::from_slice(body.get().as_bytes()).unwrap()),
            };
            Ok(HttpResponse {
                status: 200,
                content_type: Some("text/event-stream".to_string()),
                headers: Vec::new(),
                body: Box::pin(futures::stream::empty()),
            })
        }
    }

    struct StrictLimitTransport {
        requests: Mutex<Vec<Value>>,
        error_type: &'static str,
    }

    #[async_trait]
    impl HttpTransport for StrictLimitTransport {
        async fn post_json(
            &self,
            _: &str,
            _: &BTreeMap<String, String>,
            body: &std::sync::Arc<serde_json::value::RawValue>,
            _: AbortSignal,
        ) -> Result<HttpResponse, TransportError> {
            let mut requests = self.requests.lock().unwrap();
            requests.push(serde_json::from_slice(body.get().as_bytes()).unwrap());
            let rejected = requests.len() == 1;
            let body = if rejected {
                serde_json::json!({"error":{"type":self.error_type,"message":"Too many strict tools (21)"}}).to_string().into_bytes()
            } else {
                Vec::new()
            };
            Ok(HttpResponse {
                status: if rejected { 400 } else { 200 },
                headers: vec![],
                content_type: Some(
                    if rejected {
                        "application/json"
                    } else {
                        "text/event-stream"
                    }
                    .into(),
                ),
                body: Box::pin(futures::stream::iter([Ok(body)])),
            })
        }
    }

    fn strict_request(
        session: Option<&str>,
        policies: &[pi_core::ToolSchemaStrict],
    ) -> ProviderRequest {
        let mut model = ModelSpec::new("anthropic", "claude", "Claude", ANTHROPIC_MESSAGES_API);
        model.compat = Some(raw(&serde_json::json!({"supportsStrictTools":true})));
        ProviderRequest {
            model:model.id.clone(),model_spec:Some(model),system_prompt:String::new(),messages:vec![],
            tools:policies.iter().enumerate().map(|(index, strict)| pi_core::ToolSpec {
                name:format!("tool_{index}"),label:String::new(),description:String::new(),
                parameters:raw(&serde_json::json!({"type":"object","properties":{"optional":{"type":"string"}}})),
                output_schema:None,constrained_sampling:Some(pi_core::ConstrainedSampling::JsonSchema {strict:*strict}),
                execution_mode:pi_core::ToolExecutionMode::Parallel,prompt_snippet:None,prompt_guidelines:vec![],
            }).collect(),thinking_level:ThinkingLevel::Off,thinking_budgets:None,max_output_tokens:Some(100),cache_retention:None,headers:BTreeMap::new(),sampling_params:BTreeMap::new(),session_id:session.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn strict_limit_retry_preserves_required_tools_and_session_affinity() {
        use futures::StreamExt;
        use pi_core::ToolSchemaStrict::{Prefer, Require};
        let session = "anthropic-preferred-strict-fallback-test";
        pi_provider::clear_strict_tool_limits(Some(session));
        let transport = Arc::new(StrictLimitTransport {
            requests: Mutex::new(vec![]),
            error_type: "invalid_request_error",
        });
        let provider = AnthropicProvider::with_transport(
            Some(AnthropicCredential::ApiKey("fixture".into())),
            transport.clone(),
        );
        let request = strict_request(Some(session), &[Prefer, Require]);
        for first in [true, false] {
            let (_, signal) = AbortHandle::new();
            let context = ProviderCallContext::without_plugins(
                "/",
                "anthropic".into(),
                request.model.clone(),
            );
            let mut stream = provider
                .stream(request.clone(), context, signal)
                .await
                .unwrap();
            let event = stream.next().await.unwrap().unwrap();
            let pi_core::StreamEvent::Start { metadata } = event else {
                panic!("missing start")
            };
            assert_eq!(metadata.diagnostics.is_some(), first);
        }
        let bodies = transport.requests.lock().unwrap();
        assert_eq!(bodies.len(), 3);
        assert_eq!(bodies[0]["tools"][0]["strict"], true);
        for body in &bodies[1..] {
            assert!(body["tools"][0].get("strict").is_none());
            assert!(
                body["tools"][0]["input_schema"]["properties"]["optional"]
                    .get("anyOf")
                    .is_none()
            );
            assert_eq!(body["tools"][1]["strict"], true);
        }
        pi_provider::clear_strict_tool_limits(Some(session));
    }

    #[tokio::test]
    async fn required_only_or_unrelated_errors_never_downgrade() {
        use pi_core::ToolSchemaStrict::{Prefer, Require};
        for (policy, error_type) in [
            (Require, "invalid_request_error"),
            (Prefer, "authentication_error"),
        ] {
            let transport = Arc::new(StrictLimitTransport {
                requests: Mutex::new(vec![]),
                error_type,
            });
            let provider = AnthropicProvider::with_transport(
                Some(AnthropicCredential::ApiKey("fixture".into())),
                transport.clone(),
            );
            let request = strict_request(None, &[policy]);
            let context = ProviderCallContext::without_plugins(
                "/",
                "anthropic".into(),
                request.model.clone(),
            );
            let (_, signal) = AbortHandle::new();
            assert!(provider.stream(request, context, signal).await.is_err());
            assert_eq!(transport.requests.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn catalog_contains_current_claude_models() {
        let models = anthropic_models();
        let expected = [
            ("claude-haiku-4-5", 200_000, 64_000, 1.0, 5.0, 0.1, 1.25),
            (
                "claude-sonnet-4-6",
                1_000_000,
                128_000,
                3.0,
                15.0,
                0.3,
                3.75,
            ),
            ("claude-opus-4-6", 1_000_000, 128_000, 5.0, 25.0, 0.5, 6.25),
            ("claude-opus-4-7", 1_000_000, 128_000, 5.0, 25.0, 0.5, 6.25),
            ("claude-opus-4-8", 1_000_000, 128_000, 5.0, 25.0, 0.5, 6.25),
            ("claude-sonnet-5", 1_000_000, 128_000, 2.0, 10.0, 0.2, 2.5),
            ("claude-opus-5", 1_000_000, 128_000, 5.0, 25.0, 0.5, 6.25),
            ("claude-fable-5", 1_000_000, 128_000, 10.0, 50.0, 1.0, 12.5),
        ];

        assert_eq!(models.len(), 17);
        for (id, context_window, max_tokens, input_cost, output_cost, cache_read, cache_write) in
            expected
        {
            let spec = models
                .iter()
                .find(|model| model.id == ModelId::new(id))
                .unwrap_or_else(|| panic!("missing Anthropic model {id}"));
            assert_eq!(spec.context_window, context_window, "{id}");
            assert_eq!(spec.max_tokens, max_tokens, "{id}");
            assert_eq!(spec.cost.input, input_cost, "{id}");
            assert_eq!(spec.cost.output, output_cost, "{id}");
            assert_eq!(spec.cost.cache_read, cache_read, "{id}");
            assert_eq!(spec.cost.cache_write, cache_write, "{id}");
            assert_eq!(spec.input, vec![ModelInput::Text, ModelInput::Image]);
            assert!(spec.reasoning, "{id}");
        }
    }

    #[test]
    fn catalog_matches_pi_anthropic_thinking_compatibility() {
        let models = anthropic_models();
        let find = |id: &str| {
            models
                .iter()
                .find(|model| model.id == ModelId::new(id))
                .unwrap_or_else(|| panic!("missing Anthropic model {id}"))
        };

        let haiku = find("claude-haiku-4-5");
        assert_eq!(
            value(haiku.compat.as_ref().unwrap())["forceAdaptiveThinking"],
            Value::Null
        );
        assert!(haiku.thinking_level_map.is_empty());

        for id in [
            "claude-sonnet-4-6",
            "claude-opus-4-6",
            "claude-opus-4-7",
            "claude-opus-4-8",
            "claude-sonnet-5",
            "claude-opus-5",
            "claude-fable-5",
        ] {
            assert_eq!(
                value(find(id).compat.as_ref().unwrap())["forceAdaptiveThinking"],
                true,
                "{id}"
            );
        }

        assert_eq!(
            find("claude-opus-4-6").thinking_level_map["max"],
            Some("max".to_string())
        );
        assert!(
            !find("claude-opus-4-6")
                .thinking_level_map
                .contains_key("xhigh")
        );
        assert_eq!(
            find("claude-opus-4-8").thinking_level_map["xhigh"],
            Some("xhigh".to_string())
        );
        for id in ["claude-opus-4-7", "claude-opus-4-8", "claude-opus-5"] {
            assert_eq!(
                value(find(id).compat.as_ref().unwrap())["supportsTemperature"],
                false,
                "{id}"
            );
        }
        assert_eq!(
            value(find("claude-opus-5").compat.as_ref().unwrap())["allowedFallbackModels"],
            Value::Null
        );
        assert_eq!(find("claude-fable-5").thinking_level_map["off"], None);
        assert_eq!(
            value(find("claude-fable-5").compat.as_ref().unwrap())["allowedFallbackModels"][0]["model"],
            "claude-opus-4-8"
        );
    }

    #[test]
    fn compatible_endpoint_accepts_root_v1_and_full_urls() {
        let root = AnthropicCompatibleProvider::new(AnthropicCompatibleConfig::without_api_key(
            "https://example.test",
        ))
        .unwrap();
        assert_eq!(root.endpoint(), "https://example.test/v1/messages");

        let versioned = AnthropicCompatibleProvider::new(
            AnthropicCompatibleConfig::without_api_key("https://example.test/v1"),
        )
        .unwrap();
        assert_eq!(versioned.endpoint(), "https://example.test/v1/messages");

        let full = AnthropicCompatibleProvider::new(AnthropicCompatibleConfig::without_api_key(
            "https://example.test/v1/messages?region=cn",
        ))
        .unwrap();
        assert_eq!(
            full.endpoint(),
            "https://example.test/v1/messages?region=cn"
        );
    }

    #[tokio::test]
    async fn compatible_provider_sends_anthropic_headers_and_payload() {
        let transport = Arc::new(CapturingTransport::default());
        let provider = AnthropicCompatibleProvider::with_transport(
            AnthropicCompatibleConfig::new("https://example.test/v1", "configured-key")
                .provider_id("custom-provider")
                .header("X-Provider", "provider"),
            transport.clone(),
        )
        .unwrap();
        let request = ProviderRequest {
            model: ModelId::new("custom-claude"),
            model_spec: None,
            system_prompt: "system".to_string(),
            messages: Vec::new(),
            tools: Vec::new(),
            thinking_level: ThinkingLevel::Off,
            thinking_budgets: None,
            max_output_tokens: Some(4_096),
            cache_retention: None,
            headers: BTreeMap::from([
                ("x-api-key".to_string(), "request-key".to_string()),
                ("X-Request".to_string(), "request".to_string()),
            ]),
            sampling_params: BTreeMap::new(),
            session_id: None,
        };
        let context = ProviderCallContext::without_plugins(
            "/project",
            ProviderId::new("custom-provider"),
            ModelId::new("custom-claude"),
        );
        let (_, signal) = AbortHandle::new();

        let _stream = provider.stream(request, context, signal).await.unwrap();

        let captured = transport
            .request
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(captured.url, "https://example.test/v1/messages");
        assert_eq!(captured.headers["x-api-key"], "request-key");
        assert_eq!(captured.headers["anthropic-version"], "2023-06-01");
        assert_eq!(captured.headers["X-Provider"], "provider");
        assert_eq!(captured.headers["X-Request"], "request");
        assert_eq!(captured.body.as_ref().unwrap()["model"], "custom-claude");
        assert_eq!(captured.body.as_ref().unwrap()["max_tokens"], 4_096);
    }
}
