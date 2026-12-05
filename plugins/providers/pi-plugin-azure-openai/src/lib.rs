#![forbid(unsafe_code)]

//! Azure OpenAI Responses provider, catalog, and reusable wire adapter.

mod catalog;

pub use catalog::azure_openai_models;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{AbortSignal, PluginId, ProviderId};
use pi_plugin::{
    Provider, ProviderAvailability, ProviderCallContext, ProviderError, ProviderPlugin,
    ProviderRegisterContext, ProviderRequest, ProviderStream,
};
use pi_plugin_openai::responses;
use pi_provider::{
    HttpTransport, ReqwestTransport, TransportError, insert_header, post_json_with_provider_hooks,
    read_error_response,
};

mod raw_payload_adapter {
    use std::sync::Arc;

    use pi_core::json::parse_raw_value;
    use pi_plugin::ProviderError;
    use serde_json::value::RawValue;

    pub(super) fn build_request(encoded: Vec<u8>) -> Result<Arc<RawValue>, ProviderError> {
        parse_raw_value(&encoded).map_err(|error| ProviderError::Protocol(error.to_string()))
    }
}

pub const AZURE_OPENAI_RESPONSES_API: &str = "azure-openai-responses";
pub const AZURE_PROVIDER_ID: &str = "azure-openai-responses";
const DEFAULT_API_VERSION: &str = "v1";

pub struct AzureOpenAiPlugin {
    provider: Arc<dyn Provider>,
    canonical_provider: Arc<dyn Provider>,
}

impl AzureOpenAiPlugin {
    pub fn with_credential_source(
        mut self,
        source: Arc<dyn pi_provider::CredentialSource>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        self.provider = credential_provider(
            Arc::clone(&self.provider),
            Arc::clone(&source),
            Arc::clone(&transport),
            AZURE_PROVIDER_ID,
        );
        self.canonical_provider = credential_provider(
            Arc::clone(&self.canonical_provider),
            source,
            transport,
            "azure",
        );
        self
    }

    /// Read the canonical `azure` credential first, retaining the historical
    /// Rust provider id as a fallback for existing auth stores.
    pub fn with_credential_sources(
        self,
        canonical: Arc<dyn pi_provider::CredentialSource>,
        compatibility: Arc<dyn pi_provider::CredentialSource>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        self.with_credential_source(
            Arc::new(FirstCredentialSource {
                sources: [canonical, compatibility],
            }),
            transport,
        )
    }

    pub fn discover() -> Result<Self, ProviderError> {
        Self::from_stored(None)
    }

    pub fn from_stored(api_key: Option<String>) -> Result<Self, ProviderError> {
        Self::new_with_transport(
            std::env::var("AZURE_OPENAI_API_KEY").ok().or(api_key),
            Arc::new(ReqwestTransport::new()),
        )
    }

    pub fn from_stored_with_transport(
        api_key: Option<String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        Self::new_with_transport(
            std::env::var("AZURE_OPENAI_API_KEY").ok().or(api_key),
            transport,
        )
    }

    pub fn new_isolated_with_transport(
        api_key: Option<String>,
        values: &BTreeMap<String, String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        let lookup = |name: &str| {
            values
                .get(name)
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let base_url = lookup("AZURE_OPENAI_BASE_URL").or_else(|| {
            lookup("AZURE_OPENAI_RESOURCE_NAME")
                .map(|resource| format!("https://{resource}.openai.azure.com/openai/v1"))
        });
        let api_version =
            lookup("AZURE_OPENAI_API_VERSION").unwrap_or_else(|| DEFAULT_API_VERSION.to_string());
        let deployment_names = parse_deployment_name_map(
            values
                .get("AZURE_OPENAI_DEPLOYMENT_NAME_MAP")
                .map(String::as_str)
                .unwrap_or_default(),
        );
        let config = AzureOpenAiResponsesConfig {
            provider_id: ProviderId::new(AZURE_PROVIDER_ID),
            base_url,
            api_key,
            api_version,
            deployment_names,
            headers: BTreeMap::new(),
        };
        config.validate()?;
        let provider = Arc::new(AzureOpenAiResponsesProvider::with_transport(
            config.clone(),
            Arc::clone(&transport),
        )?);
        let mut canonical = config;
        canonical.provider_id = "azure".into();
        let canonical_provider = Arc::new(AzureOpenAiResponsesProvider::with_transport(
            canonical, transport,
        )?);
        Ok(Self {
            provider,
            canonical_provider,
        })
    }

    pub fn new_with_transport(
        api_key: Option<String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        let config = AzureOpenAiResponsesConfig::from_environment(api_key)?;
        let provider = Arc::new(AzureOpenAiResponsesProvider::with_transport(
            config.clone(),
            Arc::clone(&transport),
        )?);
        let mut canonical = config;
        canonical.provider_id = "azure".into();
        let canonical_provider = Arc::new(AzureOpenAiResponsesProvider::with_transport(
            canonical, transport,
        )?);
        Ok(Self {
            provider,
            canonical_provider,
        })
    }
}

#[pi_plugin::provider_plugin]
impl ProviderPlugin for AzureOpenAiPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("azure-openai-provider")
    }

    fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_provider(self.provider.clone())?;
        context.register_provider(self.canonical_provider.clone())?;
        for model in azure_openai_models() {
            let mut canonical = model.clone();
            canonical.provider = "azure".into();
            context.register_model(canonical)?;
            context.register_model(model)?;
        }
        Ok(())
    }
}

struct FirstCredentialSource {
    sources: [Arc<dyn pi_provider::CredentialSource>; 2],
}

#[async_trait]
impl pi_provider::CredentialSource for FirstCredentialSource {
    async fn check(
        &self,
        signal: &AbortSignal,
    ) -> Result<Option<pi_provider::ProviderCredential>, ProviderError> {
        for source in &self.sources {
            if let Some(credential) = source.check(signal).await? {
                return Ok(Some(credential));
            }
        }
        Ok(None)
    }

    async fn resolve(
        &self,
        signal: &AbortSignal,
    ) -> Result<Option<pi_provider::ProviderCredential>, ProviderError> {
        for source in &self.sources {
            if let Some(credential) = source.resolve(signal).await? {
                return Ok(Some(credential));
            }
        }
        Ok(None)
    }
}

fn credential_provider(
    initial: Arc<dyn Provider>,
    source: Arc<dyn pi_provider::CredentialSource>,
    transport: Arc<dyn HttpTransport>,
    provider_id: &'static str,
) -> Arc<dyn Provider> {
    Arc::new(pi_provider::CredentialProvider::new(
        initial,
        source,
        move |credential| {
            let key = credential
                .map(|credential| credential.secret.trim())
                .filter(|secret| !secret.is_empty())
                .map(str::to_owned);
            let mut config = AzureOpenAiResponsesConfig::from_environment(key)?;
            config.provider_id = provider_id.into();
            Ok(Arc::new(AzureOpenAiResponsesProvider::with_transport(
                config,
                Arc::clone(&transport),
            )?))
        },
    ))
}

#[derive(Debug, Clone)]
pub struct AzureOpenAiResponsesConfig {
    pub provider_id: ProviderId,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api_version: String,
    pub deployment_names: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
}

impl AzureOpenAiResponsesConfig {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            provider_id: ProviderId::new(AZURE_PROVIDER_ID),
            base_url: Some(base_url.into()),
            api_key: Some(api_key.into()),
            api_version: DEFAULT_API_VERSION.to_string(),
            deployment_names: BTreeMap::new(),
            headers: BTreeMap::new(),
        }
    }

    pub fn without_api_key(base_url: impl Into<String>) -> Self {
        Self {
            api_key: None,
            ..Self::new(base_url, "")
        }
    }

    pub fn from_environment(api_key: Option<String>) -> Result<Self, ProviderError> {
        let base_url = std::env::var("AZURE_OPENAI_BASE_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                std::env::var("AZURE_OPENAI_RESOURCE_NAME")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
                    .map(|resource| {
                        format!("https://{}.openai.azure.com/openai/v1", resource.trim())
                    })
            });
        let api_version = std::env::var("AZURE_OPENAI_API_VERSION")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_API_VERSION.to_string());
        let deployment_names = parse_deployment_name_map(
            &std::env::var("AZURE_OPENAI_DEPLOYMENT_NAME_MAP").unwrap_or_default(),
        );
        let config = Self {
            provider_id: ProviderId::new(AZURE_PROVIDER_ID),
            base_url,
            api_key,
            api_version,
            deployment_names,
            headers: BTreeMap::new(),
        };
        config.validate()?;
        Ok(config)
    }

    pub fn provider_id(mut self, provider_id: impl Into<ProviderId>) -> Self {
        self.provider_id = provider_id.into();
        self
    }

    pub fn api_version(mut self, api_version: impl Into<String>) -> Self {
        self.api_version = api_version.into();
        self
    }

    pub fn deployment_name(
        mut self,
        model: impl Into<String>,
        deployment: impl Into<String>,
    ) -> Self {
        self.deployment_names
            .insert(model.into(), deployment.into());
        self
    }

    fn validate(&self) -> Result<(), ProviderError> {
        if self
            .base_url
            .as_ref()
            .is_some_and(|value| value.trim().is_empty())
        {
            return Err(ProviderError::Failure(
                "Azure OpenAI base URL cannot be empty".to_string(),
            ));
        }
        if self.api_version.trim().is_empty() {
            return Err(ProviderError::Failure(
                "Azure OpenAI API version cannot be empty".to_string(),
            ));
        }
        if self
            .api_key
            .as_ref()
            .is_some_and(|key| key.contains(['\r', '\n']))
        {
            return Err(ProviderError::Failure(
                "invalid Azure OpenAI API key".to_string(),
            ));
        }
        Ok(())
    }
}

pub struct AzureOpenAiResponsesProvider {
    config: AzureOpenAiResponsesConfig,
    transport: Arc<dyn HttpTransport>,
}

impl AzureOpenAiResponsesProvider {
    pub fn new(config: AzureOpenAiResponsesConfig) -> Result<Self, ProviderError> {
        Self::with_transport(config, Arc::new(ReqwestTransport::new()))
    }

    pub fn with_transport(
        config: AzureOpenAiResponsesConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        config.validate()?;
        Ok(Self { config, transport })
    }

    fn headers(&self, request: &ProviderRequest) -> BTreeMap<String, String> {
        let mut headers = BTreeMap::new();
        insert_header(&mut headers, "Accept", "text/event-stream");
        insert_header(&mut headers, "Content-Type", "application/json");
        insert_header(&mut headers, "User-Agent", "pi-rs");
        if let Some(api_key) = &self.config.api_key {
            insert_header(&mut headers, "api-key", api_key);
        }
        for (name, value) in &self.config.headers {
            insert_header(&mut headers, name, value);
        }
        for (name, value) in &request.headers {
            insert_header(&mut headers, name, value);
        }
        headers
    }

    fn endpoint(&self, request: &ProviderRequest) -> Result<String, ProviderError> {
        // Explicit / environment Azure endpoint configuration takes precedence over catalog defaults.
        let base_url = self
            .config
            .base_url
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                request
                    .model_spec
                    .as_ref()
                    .and_then(|model| model.base_url.as_deref())
                    .filter(|value| !value.trim().is_empty())
            })
            .ok_or_else(|| {
                ProviderError::Failure(
                    "Azure OpenAI base URL is required; set AZURE_OPENAI_BASE_URL or AZURE_OPENAI_RESOURCE_NAME"
                        .to_string(),
                )
            })?;
        azure_responses_endpoint(base_url, &self.config.api_version)
    }
}

#[async_trait]
impl Provider for AzureOpenAiResponsesProvider {
    fn id(&self) -> ProviderId {
        self.config.provider_id.clone()
    }

    fn name(&self) -> String {
        if self.config.provider_id.as_str() == AZURE_PROVIDER_ID {
            "Azure OpenAI".to_string()
        } else {
            self.config.provider_id.to_string()
        }
    }

    fn availability(&self) -> ProviderAvailability {
        // Legacy model availability is an authentication check. Endpoint
        // configuration is validated only when a request is dispatched.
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
        let endpoint = self.endpoint(&request)?;
        let headers = self.headers(&request);
        if request
            .model_spec
            .as_ref()
            .is_some_and(|model| model.api == "openai-completions")
        {
            let mut config = pi_plugin_openai::OpenAiCompatibleConfig::without_api_key(
                endpoint.replace("/responses", "/chat/completions"),
            );
            config.provider_id = self.config.provider_id.clone();
            config.headers = headers;
            let original_model = request.model.clone();
            let mut request = request;
            if let Some(deployment) = self.config.deployment_names.get(request.model.as_str()) {
                request.model = deployment.clone().into();
            }
            // The route owns the resolved Azure deployment endpoint.
            if let Some(model) = &mut request.model_spec {
                model.base_url = Some(config.base_url.clone());
            }
            use futures::StreamExt;
            let stream = pi_plugin_openai::OpenAiCompatibleProvider::with_transport(
                config,
                self.transport.clone(),
            )?
            .stream(request, context, signal)
            .await?;
            return Ok(Box::pin(stream.map(move |event| {
                event.map(|mut event| {
                    if let pi_core::StreamEvent::Start { metadata } = &mut event {
                        metadata.model = original_model.clone();
                    }
                    event
                })
            })));
        }
        let original_model = request.model.clone();
        let mut wire_request = request;
        if let Some(deployment) = self.config.deployment_names.get(original_model.as_str()) {
            wire_request.model = deployment.clone().into();
        }
        let grammar = responses::grammar_properties(&wire_request)?;
        let body = responses::azure_request_body(&wire_request)?;
        let model_spec = wire_request.model_spec.clone();
        let service_tier = wire_request.service_tier.clone();
        let payload =
            raw_payload_adapter::build_request(serde_json::to_vec(&body).map_err(|error| {
                ProviderError::Failure(format!("failed to encode Azure OpenAI request: {error}"))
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
        Ok(responses::stream_with_options(
            self.config.provider_id.clone(),
            original_model,
            AZURE_OPENAI_RESPONSES_API,
            response.body,
            signal,
            grammar,
            model_spec,
            service_tier,
            false,
        ))
    }
}

fn azure_responses_endpoint(base_url: &str, api_version: &str) -> Result<String, ProviderError> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let (scheme, remainder) = trimmed.split_once("://").ok_or_else(|| {
        ProviderError::Failure(format!("invalid Azure OpenAI base URL: {base_url}"))
    })?;
    if !matches!(scheme, "http" | "https") || remainder.is_empty() || remainder.contains('#') {
        return Err(ProviderError::Failure(format!(
            "invalid Azure OpenAI base URL: {base_url}"
        )));
    }
    let (without_query, query) = remainder
        .split_once('?')
        .map_or((remainder, None), |(path, query)| (path, Some(query)));
    let (authority, path) = without_query
        .split_once('/')
        .map_or((without_query, ""), |(authority, path)| (authority, path));
    if authority.is_empty() {
        return Err(ProviderError::Failure(format!(
            "invalid Azure OpenAI base URL: {base_url}"
        )));
    }
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or(authority)
        .to_ascii_lowercase();
    let azure_host = [
        ".openai.azure.com",
        ".cognitiveservices.azure.com",
        ".ai.azure.com",
    ]
    .iter()
    .any(|suffix| host.ends_with(suffix));
    let normalized_path = path.trim_matches('/');
    let (base_path, query) =
        if azure_host && matches!(normalized_path, "" | "openai" | "openai/v1/responses") {
            ("openai/v1".to_string(), None)
        } else if normalized_path.ends_with("/responses") {
            (
                normalized_path.trim_end_matches("/responses").to_string(),
                query,
            )
        } else {
            (normalized_path.to_string(), query)
        };
    let path = if base_path.is_empty() {
        "responses".to_string()
    } else {
        format!("{base_path}/responses")
    };
    let mut parameters = query
        .map(|query| {
            query
                .split('&')
                .filter(|entry| !entry.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if !parameters.iter().any(|entry| {
        entry
            .split_once('=')
            .map_or(entry.as_str(), |(name, _)| name)
            .eq_ignore_ascii_case("api-version")
    }) {
        parameters.push(format!("api-version={}", api_version.trim()));
    }
    let query = if parameters.is_empty() {
        String::new()
    } else {
        format!("?{}", parameters.join("&"))
    };
    Ok(format!("{scheme}://{authority}/{path}{query}"))
}

fn parse_deployment_name_map(value: &str) -> BTreeMap<String, String> {
    value
        .split(',')
        .filter_map(|entry| {
            let (model, deployment) = entry.trim().split_once('=')?;
            let model = model.trim();
            let deployment = deployment.trim();
            (!model.is_empty() && !deployment.is_empty())
                .then(|| (model.to_string(), deployment.to_string()))
        })
        .collect()
}

fn map_transport_error(error: TransportError) -> ProviderError {
    error.into_provider_error()
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use futures::{StreamExt, stream};
    use pi_core::{AbortHandle, AnyModelSpec, ModelId, ModelSpec, StreamEvent, ThinkingLevel};
    use pi_plugin::ProviderCallContext;
    use pi_provider::{
        CredentialKind, CredentialSource, HttpResponse, ProviderCredential, TransportError,
    };
    use serde_json::Value;

    use super::*;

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
        ) -> Result<HttpResponse, TransportError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(TransportError::Request("unexpected request".into()))
        }
    }

    #[derive(Default)]
    struct Capture {
        url: String,
        headers: BTreeMap<String, String>,
        body: Value,
    }

    struct CapturingTransport(Arc<Mutex<Capture>>);

    #[async_trait]
    impl HttpTransport for CapturingTransport {
        async fn post_json(
            &self,
            url: &str,
            headers: &BTreeMap<String, String>,
            body: &std::sync::Arc<serde_json::value::RawValue>,
            _signal: AbortSignal,
        ) -> Result<HttpResponse, TransportError> {
            *self.0.lock().unwrap() = Capture {
                url: url.to_string(),
                headers: headers.clone(),
                body: serde_json::from_slice(body.get().as_bytes()).unwrap(),
            };
            Ok(HttpResponse {
                status: 200,
                content_type: Some("text/event-stream".to_string()),
                headers: Vec::new(),
                body: Box::pin(stream::iter([Ok(
                    b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n"
                        .to_vec(),
                )])),
            })
        }
    }

    #[tokio::test]
    async fn availability_rechecks_azure_credentials_without_requests() {
        let source = Arc::new(RotatingSource::default());
        let transport = Arc::new(NoRequestTransport::default());
        let plugin = AzureOpenAiPlugin::new_with_transport(None, transport.clone())
            .unwrap()
            .with_credential_source(source.clone(), transport.clone());
        let models = vec![AnyModelSpec::Chat(azure_openai_models().remove(0))];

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
                    .canonical_provider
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
    fn normalizes_azure_hosts_and_preserves_explicit_api_version() {
        assert_eq!(
            azure_responses_endpoint("https://demo.openai.azure.com", "2026-01-01").unwrap(),
            "https://demo.openai.azure.com/openai/v1/responses?api-version=2026-01-01"
        );
        assert_eq!(
            azure_responses_endpoint(
                "https://gateway.example/openai/v1?api-version=preview&x=1",
                "v1"
            )
            .unwrap(),
            "https://gateway.example/openai/v1/responses?api-version=preview&x=1"
        );
    }

    #[test]
    fn parses_deployment_mapping_like_current_pi() {
        assert_eq!(
            parse_deployment_name_map("gpt-5=prod, bad, gpt-4 = legacy "),
            BTreeMap::from([
                ("gpt-4".to_string(), "legacy".to_string()),
                ("gpt-5".to_string(), "prod".to_string()),
            ])
        );
    }

    #[tokio::test]
    async fn sends_api_key_and_deployment_through_responses_wire_adapter() {
        let capture = Arc::new(Mutex::new(Capture::default()));
        let provider = AzureOpenAiResponsesProvider::with_transport(
            AzureOpenAiResponsesConfig::new("https://demo.openai.azure.com", "azure-secret")
                .api_version("2026-01-01")
                .deployment_name("gpt-5", "production-gpt-5"),
            Arc::new(CapturingTransport(Arc::clone(&capture))),
        )
        .unwrap();
        let mut spec = ModelSpec::new(
            AZURE_PROVIDER_ID,
            "gpt-5",
            "GPT-5",
            AZURE_OPENAI_RESPONSES_API,
        );
        spec.reasoning = true;
        let request = ProviderRequest {
            model: ModelId::new("gpt-5"),
            model_spec: Some(spec),
            system_prompt: "system".to_string(),
            messages: Vec::new(),
            tools: Vec::new(),
            thinking_level: ThinkingLevel::High,
            thinking_budgets: None,
            max_output_tokens: Some(1),
            cache_retention: None,
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: Some("session-1".to_string()),
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let (_, signal) = AbortHandle::new();
        let events = provider
            .stream(
                request,
                ProviderCallContext::without_plugins(
                    ProviderId::new(AZURE_PROVIDER_ID),
                    ModelId::new("gpt-5"),
                ),
                signal,
            )
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert!(matches!(
            events.first(),
            Some(Ok(StreamEvent::Start { metadata }))
                if metadata.api == AZURE_OPENAI_RESPONSES_API
        ));
        let capture = capture.lock().unwrap();
        assert_eq!(
            capture.url,
            "https://demo.openai.azure.com/openai/v1/responses?api-version=2026-01-01"
        );
        assert_eq!(capture.headers["api-key"], "azure-secret");
        assert!(!capture.headers.contains_key("Authorization"));
        assert_eq!(capture.body["model"], "production-gpt-5");
        assert_eq!(capture.body["max_output_tokens"], 16);
    }
    #[tokio::test]
    async fn chat_route_uses_deployment_but_preserves_catalog_identity() {
        let capture = Arc::new(Mutex::new(Capture::default()));
        let provider = AzureOpenAiResponsesProvider::with_transport(
            AzureOpenAiResponsesConfig::new("https://demo.openai.azure.com", "fixture")
                .deployment_name("catalog-model", "deployment"),
            Arc::new(CapturingTransport(capture.clone())),
        )
        .unwrap();
        let request = ProviderRequest {
            model: "catalog-model".into(),
            model_spec: Some(ModelSpec::new(
                "azure",
                "catalog-model",
                "Model",
                "openai-completions",
            )),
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
        let (_, signal) = AbortHandle::new();
        let mut stream = provider
            .stream(
                request,
                ProviderCallContext::without_plugins("azure".into(), "catalog-model".into()),
                signal,
            )
            .await
            .unwrap();
        let first = stream.next().await.unwrap().unwrap();
        assert!(
            matches!(first, StreamEvent::Start { metadata } if metadata.model.as_str() == "catalog-model")
        );
        let capture = capture.lock().unwrap();
        assert_eq!(
            capture.url,
            "https://demo.openai.azure.com/openai/v1/chat/completions?api-version=v1"
        );
        assert_eq!(capture.body["model"], "deployment");
        assert_eq!(capture.headers["api-key"], "fixture");
    }

    #[test]
    fn azure_responses_defaults_strict_mode_and_omits_prompt_cache_retention() {
        let mut spec = ModelSpec::new(
            AZURE_PROVIDER_ID,
            "gpt-5",
            "GPT-5",
            AZURE_OPENAI_RESPONSES_API,
        );
        spec.reasoning = true;
        let tool = pi_core::ToolSpec {
            name: "read".into(),
            label: "Read".into(),
            description: "Read file".into(),
            parameters: pi_core::json::parse_raw_value(
                br#"{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}"#,
            )
            .unwrap(),
            output_schema: None,
            constrained_sampling: Some(pi_core::ConstrainedSampling::JsonSchema {
                strict: pi_core::ToolSchemaStrict::Prefer,
            }),
            execution_mode: pi_core::ToolExecutionMode::Parallel,
            prompt_snippet: None,
            prompt_guidelines: vec![],
        };
        let req = ProviderRequest {
            model: ModelId::new("gpt-5"),
            model_spec: Some(spec),
            system_prompt: String::new(),
            messages: vec![],
            tools: vec![tool],
            thinking_level: ThinkingLevel::Off,
            thinking_budgets: None,
            max_output_tokens: Some(100),
            cache_retention: Some(pi_plugin::CacheRetention::Long),
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: Some("sess-1".into()),
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let body = responses::azure_request_body(&req).unwrap();
        assert_eq!(body["tools"][0]["strict"], true);
        assert!(body.get("prompt_cache_retention").is_none());
        assert!(body.get("prompt_cache_options").is_none());
        assert_eq!(body["prompt_cache_key"], "sess-1");

        // Azure /openai/v1/responses clears stale query string before appending api-version
        assert_eq!(
            azure_responses_endpoint(
                "https://demo.openai.azure.com/openai/v1/responses?stale=1",
                "v1"
            )
            .unwrap(),
            "https://demo.openai.azure.com/openai/v1/responses?api-version=v1"
        );
    }
}
