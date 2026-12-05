#![forbid(unsafe_code)]

mod messages;
mod oauth;
mod threads;

pub use oauth::{OAuthCredential, OAuthStart, complete_oauth, refresh, start_oauth};
pub use threads::clear_message_thread_state;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use messages::{
    AnthropicMode, AnthropicSessionAffinityFormat, AnthropicStreamOptions, build_request_with_env,
    compatibility_with_base_url, stream_with_options,
};
use pi_core::{AbortSignal, Environment, ModelSpec, PluginId, ProviderId, ThinkingLevel};
use pi_plugin::{
    CacheRetention, Provider, ProviderAvailability, ProviderCallContext, ProviderError,
    ProviderPlugin, ProviderRegisterContext, ProviderRequest, ProviderStream,
};
use pi_provider::{
    HttpTransport, ReqwestTransport, TransportError, insert_header,
    insert_openrouter_attribution_headers, is_openrouter_endpoint, post_json_with_provider_hooks,
    read_error_response, resolve_cache_retention,
};

pub use messages::{AnthropicFallbackModel, AnthropicMessagesCompat};

const PROVIDER_ID: &str = "anthropic";
pub const ANTHROPIC_MESSAGES_API: &str = "anthropic-messages";
const ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
const CLAUDE_CODE_VERSION: &str = "2.1.322";
const FINE_GRAINED_TOOL_STREAMING_BETA: &str = "fine-grained-tool-streaming-2025-05-14";
const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";
const SERVER_SIDE_FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const MID_CONVERSATION_OUTPUT_CONFIG_BETA: &str = "mid-conversation-output-config-2026-07-01";
const THINKING_BINDING_CONTROLS_BETA: &str = "thinking-binding-controls-2026-08-01";
const INLINE_TOOLS_BETA: &str = "inline-tools-2026-09-15";
const MESSAGE_THREADS_BETA: &str = "message-threads-2026-08-12";

fn is_oauth_token(secret: &str) -> bool {
    secret.contains("sk-ant-oat")
}

fn has_header_ignore_ascii_case(headers: &BTreeMap<String, String>, name: &str) -> bool {
    headers
        .iter()
        .any(|(key, value)| key.eq_ignore_ascii_case(name) && !value.trim().is_empty())
}

fn has_request_auth_headers(headers: &BTreeMap<String, String>) -> bool {
    has_header_ignore_ascii_case(headers, "authorization")
        || has_header_ignore_ascii_case(headers, "x-api-key")
        || has_header_ignore_ascii_case(headers, "cf-aig-authorization")
}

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

    fn is_oauth(&self) -> bool {
        self.config.api_key.as_deref().is_some_and(is_oauth_token)
    }

    fn headers(
        &self,
        request: &ProviderRequest,
        env: &Environment,
        mode: AnthropicMode,
        is_openrouter: bool,
    ) -> BTreeMap<String, String> {
        let mut headers = BTreeMap::new();
        insert_header(&mut headers, "Accept", "text/event-stream");
        insert_header(&mut headers, "Content-Type", "application/json");
        insert_header(&mut headers, "anthropic-version", "2023-06-01");
        insert_header(
            &mut headers,
            "anthropic-dangerous-direct-browser-access",
            "true",
        );
        if let Some(api_key) = &self.config.api_key {
            if mode == AnthropicMode::ClaudeCode {
                insert_header(&mut headers, "Authorization", format!("Bearer {api_key}"));
                insert_header(
                    &mut headers,
                    "user-agent",
                    format!("claude-cli/{CLAUDE_CODE_VERSION}"),
                );
                insert_header(&mut headers, "x-app", "cli");
            } else {
                insert_header(&mut headers, "x-api-key", api_key);
            }
        }
        if is_openrouter {
            insert_openrouter_attribution_headers(&mut headers);
        }
        apply_session_affinity_headers(
            &mut headers,
            request,
            Some(env),
            Some(&self.config.base_url),
            mode,
            self.config.provider_id.as_str(),
        );
        for (name, value) in &self.config.headers {
            insert_header(&mut headers, name, value);
        }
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
        match &self.credential {
            Some(AnthropicCredential::ClaudeCodeOAuth(_)) => true,
            Some(AnthropicCredential::ApiKey(key) | AnthropicCredential::Bearer(key)) => {
                is_oauth_token(key)
            }
            None => false,
        }
    }

    fn headers(
        &self,
        request: &ProviderRequest,
        env: &Environment,
        mode: AnthropicMode,
    ) -> Result<BTreeMap<String, String>, ProviderError> {
        if self.credential.is_none() && !has_request_auth_headers(&request.headers) {
            return Err(ProviderError::Failure(
                "Anthropic requires ANTHROPIC_API_KEY, ANTHROPIC_AUTH_TOKEN, or ANTHROPIC_OAUTH_TOKEN"
                    .to_string(),
            ));
        }
        let mut headers = BTreeMap::from([
            ("Accept".to_string(), "text/event-stream".to_string()),
            ("Content-Type".to_string(), "application/json".to_string()),
            ("anthropic-version".to_string(), "2023-06-01".to_string()),
            (
                "anthropic-dangerous-direct-browser-access".to_string(),
                "true".to_string(),
            ),
        ]);
        if let Some(credential) = &self.credential {
            match credential {
                AnthropicCredential::ApiKey(key) if !is_oauth_token(key) => {
                    headers.insert("x-api-key".to_string(), key.clone());
                }
                AnthropicCredential::Bearer(token) if !is_oauth_token(token) => {
                    headers.insert("Authorization".to_string(), format!("Bearer {token}"));
                }
                AnthropicCredential::ClaudeCodeOAuth(token)
                | AnthropicCredential::ApiKey(token)
                | AnthropicCredential::Bearer(token) => {
                    headers.insert("Authorization".to_string(), format!("Bearer {token}"));
                    headers.insert(
                        "user-agent".to_string(),
                        format!("claude-cli/{CLAUDE_CODE_VERSION}"),
                    );
                    headers.insert("x-app".to_string(), "cli".to_string());
                }
            }
        }
        apply_session_affinity_headers(
            &mut headers,
            request,
            Some(env),
            Some(ENDPOINT),
            mode,
            PROVIDER_ID,
        );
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
        let mode = if self.is_oauth() {
            AnthropicMode::ClaudeCode
        } else {
            AnthropicMode::Standard
        };
        let headers = self.headers(&request, context.env(), mode)?;
        let endpoint = request
            .model_spec
            .as_ref()
            .and_then(|model| model.base_url.as_deref())
            .map(messages_endpoint)
            .unwrap_or_else(|| ENDPOINT.to_string());
        let fallback_base = request
            .model_spec
            .as_ref()
            .and_then(|model| model.base_url.as_deref())
            .unwrap_or(ENDPOINT)
            .to_string();
        stream_messages(
            &self.transport,
            ProviderId::new(PROVIDER_ID),
            &endpoint,
            &fallback_base,
            headers,
            None,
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
        let mode = if self.is_oauth() {
            AnthropicMode::ClaudeCode
        } else {
            AnthropicMode::Standard
        };
        let effective_base = request
            .model_spec
            .as_ref()
            .and_then(|model| model.base_url.as_deref())
            .unwrap_or(&self.config.base_url)
            .to_string();
        let effective_provider = request
            .model_spec
            .as_ref()
            .map_or(self.config.provider_id.as_str(), |spec| {
                spec.provider.as_str()
            });
        let openrouter = is_openrouter_endpoint(effective_provider, Some(&effective_base));
        let headers = self.headers(&request, context.env(), mode, openrouter);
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
            &effective_base,
            headers,
            Some(&self.config.headers),
            request.model.clone(),
            request,
            context,
            signal,
            mode,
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

fn make_diagnostic(value: serde_json::Value) -> Arc<serde_json::value::RawValue> {
    pi_core::json::parse_raw_value(
        &serde_json::to_vec(&value).expect("provider diagnostic JSON always serializes"),
    )
    .expect("serialized provider diagnostic is valid JSON")
}

#[allow(clippy::too_many_arguments)]
async fn stream_messages(
    transport: &Arc<dyn HttpTransport>,
    provider_id: ProviderId,
    endpoint: &str,
    base_url: &str,
    base_headers: BTreeMap<String, String>,
    config_headers: Option<&BTreeMap<String, String>>,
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
    let compat = compatibility_with_base_url(&request, Some(base_url));
    let cache_retention = resolve_cache_retention(request.cache_retention, Some(context.env()));
    let thread_session_id =
        if compat.supports_message_threads && cache_retention != CacheRetention::None {
            request
                .session_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        } else {
            None
        };

    let mut diagnostics: Vec<Arc<serde_json::value::RawValue>> = Vec::new();
    let (response, provider_thinking_level, thread_context) = loop {
        let built = build_request_with_env(&request, mode, Some(context.env()), Some(base_url))?;
        let mut headers = base_headers.clone();
        let betas = compute_beta_features(
            &request,
            mode,
            Some(base_url),
            config_headers,
            &request.headers,
            built.native_tool_changes,
            thread_session_id.is_some(),
        );
        if !betas.is_empty() {
            insert_header(&mut headers, "anthropic-beta", betas.join(","));
        }
        let has_preferred = request
            .tools
            .iter()
            .filter(|tool| pi_provider::prefers_json_schema_sampling(tool))
            .any(|tool| {
                let name = messages::outbound_tool_name(&tool.name, mode);
                built.body["tools"].as_array().is_some_and(|tools| {
                    tools
                        .iter()
                        .any(|entry| entry["name"] == name && entry["strict"] == true)
                })
            });
        let full_payload = messages::raw_payload_adapter::build_request(
            serde_json::to_vec(&built.body).map_err(|error| {
                ProviderError::Failure(format!("failed to encode Anthropic request: {error}"))
            })?,
        )?;
        let full_payload = context
            .before_provider_request(&signal, full_payload)
            .await?;
        let full_params: serde_json::Value =
            serde_json::from_str(full_payload.get()).unwrap_or_else(|_| built.body.clone());

        let prepared_thread = thread_session_id.as_deref().and_then(|session_id| {
            threads::prepare_thread_request(
                session_id,
                provider_id.as_str(),
                base_url,
                &betas,
                &full_params,
            )
        });
        let wire_payload = if let Some(ref prepared) = prepared_thread {
            messages::raw_payload_adapter::build_request(
                serde_json::to_vec(&prepared.body).map_err(|error| {
                    ProviderError::Failure(format!(
                        "failed to encode Anthropic thread request: {error}"
                    ))
                })?,
            )?
        } else {
            full_payload.clone()
        };

        let mut used_thread = prepared_thread.is_some();
        let mut response = post_json_with_provider_hooks(
            transport.as_ref(),
            &context,
            endpoint,
            headers.clone(),
            &wire_payload,
            signal.clone(),
        )
        .await
        .map_err(map_transport_error)?;

        if !(200..300).contains(&response.status)
            && let Some(ref prepared) = prepared_thread
            && !signal.is_aborted()
        {
            let status = response.status;
            let message = read_error_response(response)
                .await
                .map_err(map_transport_error)?;
            if let Some(action) = threads::classify_thread_error(status, &message) {
                let (reason, retry_payload, disable_after_ok) = match action {
                    threads::ThreadErrorAction::StartNewThread { reason } => {
                        let created =
                            threads::create_thread_request(&prepared.session_id, &full_params);
                        let payload = messages::raw_payload_adapter::build_request(
                            serde_json::to_vec(&created.body).map_err(|error| {
                                ProviderError::Failure(format!(
                                    "failed to encode Anthropic retry thread request: {error}"
                                ))
                            })?,
                        )?;
                        (reason, payload, false)
                    }
                    threads::ThreadErrorAction::DisableThreads { reason } => {
                        (reason, full_payload.clone(), true)
                    }
                };
                diagnostics.push(make_diagnostic(serde_json::json!({
                    "type": "anthropic_thread_fallback",
                    "timestamp": pi_utils::time::unix_timestamp_ms(),
                    "error": {"message": message},
                    "details": {"reason": reason}
                })));
                response = post_json_with_provider_hooks(
                    transport.as_ref(),
                    &context,
                    endpoint,
                    headers.clone(),
                    &retry_payload,
                    signal.clone(),
                )
                .await
                .map_err(map_transport_error)?;
                if (200..300).contains(&response.status) {
                    if disable_after_ok {
                        threads::mark_threads_off(&prepared.session_id);
                        used_thread = false;
                    }
                } else {
                    let retry_status = response.status;
                    let retry_message = read_error_response(response)
                        .await
                        .map_err(map_transport_error)?;
                    let invalid_request = retry_message
                        .split_once('\n')
                        .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok())
                        .is_some_and(|body| body["error"]["type"] == "invalid_request_error");
                    if disabled
                        || !has_preferred
                        || signal.is_aborted()
                        || retry_status != 400
                        || !invalid_request
                        || !pi_provider::is_strict_tool_limit_error(&retry_message)
                    {
                        return Err(ProviderError::Failure(retry_message));
                    }
                    disabled = true;
                    pi_provider::mark_strict_tool_limits_exceeded(request.session_id.as_deref());
                    pi_provider::disable_preferred_strict_tools(&mut request.tools);
                    diagnostics.push(make_diagnostic(serde_json::json!({
                        "type": "anthropic_strict_tools_fallback",
                        "timestamp": pi_utils::time::unix_timestamp_ms(),
                        "error": {"message": retry_message},
                        "details": {"reason": "strict_tool_limits_exceeded"}
                    })));
                    continue;
                }
            } else {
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
                diagnostics.push(make_diagnostic(serde_json::json!({
                    "type": "anthropic_strict_tools_fallback",
                    "timestamp": pi_utils::time::unix_timestamp_ms(),
                    "error": {"message": message},
                    "details": {"reason": "strict_tool_limits_exceeded"}
                })));
                continue;
            }
        }

        if (200..300).contains(&response.status) {
            let thread_ctx = if used_thread {
                thread_session_id
                    .as_ref()
                    .map(|session_id| threads::ThreadContext {
                        session_id: session_id.clone(),
                        provider: provider_id.as_str().to_string(),
                        base_url: base_url.to_string(),
                        betas,
                        full_params,
                    })
            } else {
                None
            };
            break (response, built.provider_thinking_level, thread_ctx);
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
        diagnostics.push(make_diagnostic(serde_json::json!({
            "type": "anthropic_strict_tools_fallback",
            "timestamp": pi_utils::time::unix_timestamp_ms(),
            "error": {"message": message},
            "details": {"reason": "strict_tool_limits_exceeded"}
        })));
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
    let openrouter = is_openrouter_endpoint(provider_id.as_str(), Some(base_url));
    let tool_names: Vec<String> = request.tools.iter().map(|tool| tool.name.clone()).collect();
    let mut stream = stream_with_options(
        provider_id,
        model,
        ANTHROPIC_MESSAGES_API,
        response.body,
        signal,
        AnthropicStreamOptions {
            mode,
            tool_names,
            model_spec: request.model_spec,
            is_openrouter: openrouter,
            allowed_fallback_models: compat.allowed_fallback_models,
            provider_thinking_level,
            allow_empty_signature: compat.allow_empty_signature,
            thread_context,
        },
    );
    for diagnostic in diagnostics {
        stream = pi_provider::with_provider_diagnostic(stream, Some(diagnostic));
    }
    Ok(stream)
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

fn apply_session_affinity_headers(
    headers: &mut BTreeMap<String, String>,
    request: &ProviderRequest,
    env: Option<&Environment>,
    base_url: Option<&str>,
    mode: AnthropicMode,
    provider_id: &str,
) {
    if mode == AnthropicMode::ClaudeCode
        || provider_id == "github-copilot"
        || request
            .model_spec
            .as_ref()
            .is_some_and(|m| m.provider.as_str() == "github-copilot")
    {
        return;
    }
    if resolve_cache_retention(request.cache_retention, env) == CacheRetention::None {
        return;
    }
    let compat = compatibility_with_base_url(request, base_url);
    if !compat.send_session_affinity_headers {
        return;
    }
    let Some(session_id) = request
        .session_id
        .as_deref()
        .filter(|value| !value.is_empty())
    else {
        return;
    };
    let header_name = match compat.session_affinity_format {
        AnthropicSessionAffinityFormat::Openrouter => "x-session-id",
        AnthropicSessionAffinityFormat::Anthropic => "x-session-affinity",
    };
    insert_header(headers, header_name, session_id);
}

fn compute_beta_features(
    request: &ProviderRequest,
    mode: AnthropicMode,
    base_url: Option<&str>,
    config_headers: Option<&BTreeMap<String, String>>,
    request_headers: &BTreeMap<String, String>,
    native_tool_changes: bool,
    message_threads: bool,
) -> Vec<String> {
    // Explicit anthropic-beta override wins over auto-computed betas (matching legacy/pi getBetaFeatures).
    let mut configured: Option<&str> = None;
    for source in [config_headers, Some(request_headers)]
        .into_iter()
        .flatten()
    {
        for (name, value) in source {
            if name.eq_ignore_ascii_case("anthropic-beta") {
                configured = Some(value.as_str());
            }
        }
    }
    if let Some(explicit) = configured {
        let mut dedup = Vec::new();
        for item in explicit
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
        {
            if !dedup.iter().any(|existing| existing == item) {
                dedup.push(item.to_string());
            }
        }
        return dedup;
    }

    let compat = compatibility_with_base_url(request, base_url);
    let mut list: Vec<&'static str> = Vec::new();
    if mode == AnthropicMode::ClaudeCode {
        list.push("claude-code-20250219");
        list.push("oauth-2025-04-20");
    }
    if !request.tools.is_empty() && !compat.supports_eager_tool_input_streaming {
        list.push(FINE_GRAINED_TOOL_STREAMING_BETA);
    }
    let reasoning_model = request
        .model_spec
        .as_ref()
        .is_some_and(|model| model.reasoning);
    if reasoning_model
        && request.thinking_level != ThinkingLevel::Off
        && !compat.force_adaptive_thinking
        && !compat.supports_mid_convo_effort
    {
        list.push(INTERLEAVED_THINKING_BETA);
    }
    if !compat.allowed_fallback_models.is_empty() {
        list.push(SERVER_SIDE_FALLBACK_BETA);
    }
    if compat.supports_mid_convo_effort {
        list.push(MID_CONVERSATION_OUTPUT_CONFIG_BETA);
        list.push(THINKING_BINDING_CONTROLS_BETA);
    }
    if native_tool_changes {
        list.push(INLINE_TOOLS_BETA);
    }
    if message_threads {
        list.push(MESSAGE_THREADS_BETA);
    }
    list.into_iter().map(str::to_string).collect()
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
         service_tier: None, thinking_display: None, metadata_user_id: None }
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
            let context =
                ProviderCallContext::without_plugins("anthropic".into(), request.model.clone());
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
            let context =
                ProviderCallContext::without_plugins("anthropic".into(), request.model.clone());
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
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let context = ProviderCallContext::without_plugins(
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

    #[tokio::test]
    async fn anthropic_headers_handle_openrouter_affinity_betas_oauth_and_header_owned_auth() {
        let transport = Arc::new(CapturingTransport::default());
        let provider = AnthropicCompatibleProvider::with_transport(
            AnthropicCompatibleConfig::new("https://openrouter.ai/api/v1", "or-key")
                .provider_id("openrouter"),
            transport.clone(),
        )
        .unwrap();
        let mut model = ModelSpec::new(
            "openrouter",
            "anthropic/claude-3.7-sonnet",
            "Claude",
            ANTHROPIC_MESSAGES_API,
        );
        model.base_url = Some("https://openrouter.ai/api/v1".into());
        model.reasoning = true;
        model.compat = Some(raw(&serde_json::json!({
            "allowedFallbackModels": ["claude-opus-4-8"]
        })));
        let req = ProviderRequest {
            model: model.id.clone(),
            model_spec: Some(model),
            system_prompt: "sys".into(),
            messages: vec![],
            tools: vec![],
            thinking_level: ThinkingLevel::High,
            thinking_budgets: None,
            max_output_tokens: Some(4096),
            cache_retention: None,
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: Some("sess-or".into()),
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let context = ProviderCallContext::without_plugins("openrouter".into(), req.model.clone());
        let _ = provider
            .stream(req, context, AbortHandle::new().1)
            .await
            .unwrap();
        {
            let captured = transport.request.lock().unwrap();
            assert_eq!(captured.headers["x-session-id"], "sess-or");
            assert_eq!(captured.headers["HTTP-Referer"], "https://pi.dev");
            let beta = &captured.headers["anthropic-beta"];
            assert!(beta.contains(INTERLEAVED_THINKING_BETA));
            assert!(beta.contains(SERVER_SIDE_FALLBACK_BETA));
        }

        // Header-owned auth works on AnthropicProvider without configured credential
        let transport2 = Arc::new(CapturingTransport::default());
        let no_cred = AnthropicProvider::with_transport(None, transport2.clone());
        let mut req2 = strict_request(None, &[]);
        req2.headers
            .insert("cf-aig-authorization".into(), "Bearer cf-token".into());
        req2.headers
            .insert("anthropic-beta".into(), "custom-beta-1".into());
        let _ = no_cred
            .stream(
                req2,
                ProviderCallContext::without_plugins("anthropic".into(), "claude".into()),
                AbortHandle::new().1,
            )
            .await
            .unwrap();
        let captured2 = transport2.request.lock().unwrap();
        assert_eq!(captured2.headers["cf-aig-authorization"], "Bearer cf-token");
        assert_eq!(captured2.headers["anthropic-beta"], "custom-beta-1");
    }

    struct ScriptedThreadTransport {
        responses: Mutex<std::collections::VecDeque<(u16, String, Vec<u8>)>>,
        requests: Mutex<Vec<(BTreeMap<String, String>, Value)>>,
    }

    #[async_trait]
    impl HttpTransport for ScriptedThreadTransport {
        async fn post_json(
            &self,
            _: &str,
            headers: &BTreeMap<String, String>,
            body: &Arc<serde_json::value::RawValue>,
            _: AbortSignal,
        ) -> Result<HttpResponse, TransportError> {
            self.requests.lock().unwrap().push((
                headers.clone(),
                serde_json::from_slice(body.get().as_bytes()).unwrap(),
            ));
            let (status, content_type, bytes) = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted response");
            Ok(HttpResponse {
                status,
                content_type: Some(content_type),
                headers: Vec::new(),
                body: Box::pin(futures::stream::iter([Ok(bytes)])),
            })
        }
    }

    fn sse_reply(reply_id: &str, text: &str) -> Vec<u8> {
        format!(
            concat!(
                "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"{}\",\"model\":\"claude-opus-5\",\"usage\":{{\"input_tokens\":10}}}}}}\n\n",
                "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n",
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{}\"}}}}\n\n",
                "event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n",
                "event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":5}}}}\n\n",
                "event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
            ),
            reply_id, text
        )
        .into_bytes()
    }

    #[tokio::test]
    async fn message_threads_create_continue_and_fallback_cleanly() {
        use futures::StreamExt;
        use pi_core::{Message, Usage, UserMessage};

        let make_assistant = |text: &str, ts: i64| -> Message {
            serde_json::from_value(serde_json::json!({
                "role": "assistant",
                "content": [{"type": "text", "text": text}],
                "provider": "anthropic",
                "api": ANTHROPIC_MESSAGES_API,
                "model": "claude-opus-5",
                "usage": Usage::default(),
                "stopReason": "stop",
                "timestamp": ts,
                "providerThinkingLevel": "high"
            }))
            .unwrap()
        };

        let session = "anthropic-threads-lifecycle-test";
        clear_message_thread_state(Some(session));

        let transport = Arc::new(ScriptedThreadTransport {
            responses: Mutex::new(std::collections::VecDeque::from([
                // Turn 1: create succeeds -> records reply msg_1
                (200, "text/event-stream".into(), sse_reply("msg_1", "hello")),
                // Turn 2: continue hits thread_not_found -> retries with create -> records msg_2
                (
                    404,
                    "application/json".into(),
                    serde_json::json!({
                        "error": {
                            "type": "not_found_error",
                            "message": "Thread not found",
                            "details": {"error_code": "thread_not_found"}
                        }
                    })
                    .to_string()
                    .into_bytes(),
                ),
                (200, "text/event-stream".into(), sse_reply("msg_2", "world")),
                // Turn 3: continue hits thread_unsupported_request -> retries without thread & disables
                (
                    400,
                    "application/json".into(),
                    serde_json::json!({
                        "error": {
                            "type": "invalid_request_error",
                            "message": "Unsupported thread",
                            "details": {"error_code": "thread_unsupported_request"}
                        }
                    })
                    .to_string()
                    .into_bytes(),
                ),
                (200, "text/event-stream".into(), sse_reply("msg_3", "plain")),
                // Turn 4: threads are now off for session -> sends full request without thread
                (200, "text/event-stream".into(), sse_reply("msg_4", "done")),
            ])),
            requests: Mutex::new(Vec::new()),
        });

        let provider = AnthropicProvider::with_transport(
            Some(AnthropicCredential::ApiKey("sk-test".into())),
            transport.clone(),
        );
        let mut model = ModelSpec::new(
            "anthropic",
            "claude-opus-5",
            "Claude Opus 5",
            ANTHROPIC_MESSAGES_API,
        );
        model.reasoning = true;
        model.compat = Some(raw(&serde_json::json!({
            "forceAdaptiveThinking": true,
            "supportsMidConvoEffort": true,
            "supportsMessageThreads": true
        })));

        let make_req = |messages: Vec<Message>| ProviderRequest {
            model: model.id.clone(),
            model_spec: Some(model.clone()),
            system_prompt: "sys".into(),
            messages,
            tools: vec![],
            thinking_level: ThinkingLevel::High,
            thinking_budgets: None,
            max_output_tokens: Some(4096),
            cache_retention: Some(CacheRetention::Short),
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: Some(session.into()),
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };

        let run_turn = |req: ProviderRequest| {
            let provider = &provider;
            async move {
                let ctx =
                    ProviderCallContext::without_plugins("anthropic".into(), req.model.clone());
                let mut stream = provider
                    .stream(req, ctx, AbortHandle::new().1)
                    .await
                    .unwrap();
                let mut start_meta = None;
                while let Some(item) = stream.next().await {
                    let ev = item.unwrap();
                    if let pi_core::StreamEvent::Start { metadata } = ev {
                        start_meta = Some(metadata);
                    }
                }
                start_meta.unwrap()
            }
        };

        // Turn 1
        let m1 = Message::User(UserMessage::text("turn 1", 1));
        let meta1 = run_turn(make_req(vec![m1.clone()])).await;
        assert_eq!(meta1.provider_thinking_level.as_deref(), Some("high"));
        assert!(meta1.diagnostics.is_none());

        // Turn 2 (continue msg_1 -> thread_not_found -> retry create)
        let a1 = make_assistant("hello", 2);
        let m2 = Message::User(UserMessage::text("turn 2", 3));
        let meta2 = run_turn(make_req(vec![m1.clone(), a1.clone(), m2.clone()])).await;
        let diags2 = meta2.diagnostics.expect("thread_not_found diagnostic");
        assert!(diags2[0].get().contains("anthropic_thread_fallback"));
        assert!(diags2[0].get().contains("thread_not_found"));

        // Turn 3 (continue msg_2 -> thread_unsupported_request -> retry plain + mark off)
        let a2 = make_assistant("world", 4);
        let m3 = Message::User(UserMessage::text("turn 3", 5));
        let history3 = vec![m1, a1, m2, a2, m3];
        let meta3 = run_turn(make_req(history3.clone())).await;
        let diags3 = meta3.diagnostics.expect("unsupported diagnostic");
        assert!(diags3[0].get().contains("thread_unsupported_request"));

        // Turn 4 (threads disabled -> sends plain request)
        let mut history4 = history3;
        history4.push(make_assistant("plain", 6));
        history4.push(Message::User(UserMessage::text("turn 4", 7)));
        let meta4 = run_turn(make_req(history4)).await;
        assert!(meta4.diagnostics.is_none());

        let sent = transport.requests.lock().unwrap();
        assert_eq!(sent.len(), 6);
        // Beta header on turn 1 contains all mid-convo effort + thread betas
        let beta0 = &sent[0].0["anthropic-beta"];
        assert!(beta0.contains(MID_CONVERSATION_OUTPUT_CONFIG_BETA));
        assert!(beta0.contains(THINKING_BINDING_CONTROLS_BETA));
        assert!(beta0.contains(MESSAGE_THREADS_BETA));
        // Request 0: create
        assert_eq!(sent[0].1["thread"]["type"], "create");
        // Request 1: continue msg_1 with omitted system & only trailing delta messages (user + effort marker)
        assert_eq!(sent[1].1["thread"]["type"], "continue");
        assert_eq!(sent[1].1["thread"]["previous_message_id"], "msg_1");
        assert!(sent[1].1.get("system").is_none());
        let cont_msgs = sent[1].1["messages"].as_array().unwrap();
        assert_eq!(cont_msgs.len(), 2);
        assert_eq!(cont_msgs[0]["role"], "user");
        assert_eq!(cont_msgs[1]["role"], "system");
        assert_eq!(cont_msgs[1]["output_config"]["effort"], "high");
        // Request 2: retry create after thread_not_found (full system & messages restored)
        assert_eq!(sent[2].1["thread"]["type"], "create");
        assert!(sent[2].1.get("system").is_some());
        // Request 3: continue msg_2
        assert_eq!(sent[3].1["thread"]["type"], "continue");
        assert_eq!(sent[3].1["thread"]["previous_message_id"], "msg_2");
        // Request 4: retry plain without thread
        assert!(sent[4].1.get("thread").is_none());
        // Request 5: turn 4 with threads off -> no thread field
        assert!(sent[5].1.get("thread").is_none());

        clear_message_thread_state(Some(session));
    }
}
