#![forbid(unsafe_code)]

mod catalog;
mod oauth;

pub use catalog::github_copilot_models;
pub use oauth::{
    DeviceAuthorization as GitHubCopilotDeviceAuthorization,
    OAuthCredential as GitHubCopilotOAuthCredential, normalize_enterprise_domain,
    poll_device_authorization as poll_github_copilot_device_authorization,
    refresh as refresh_github_copilot_oauth,
    start_device_authorization as start_github_copilot_device_authorization,
};

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{AbortSignal, ContentBlock, Message, PluginId, ProviderId};
use pi_plugin::{
    Provider, ProviderAvailability, ProviderCallContext, ProviderError, ProviderPlugin,
    ProviderRegisterContext, ProviderRequest, ProviderStream,
};
use pi_plugin_anthropic::{
    ANTHROPIC_MESSAGES_API, AnthropicCompatibleConfig, AnthropicCompatibleProvider,
};
use pi_plugin_openai::{
    OPENAI_RESPONSES_API, OpenAiCompatibleConfig, OpenAiCompatibleProvider,
    OpenAiResponsesCompatibleProvider,
};
use pi_provider::{HttpTransport, ReqwestTransport, insert_header};
use reqwest::Url;

pub const GITHUB_COPILOT_PROVIDER_ID: &str = "github-copilot";
pub const COPILOT_BASE_URL: &str = "https://api.individual.githubcopilot.com";
const OPENAI_COMPLETIONS_API: &str = "openai-completions";

#[derive(Clone, Copy)]
pub struct GitHubCopilotStoredCredential<'a> {
    pub token: &'a str,
    pub enterprise_domain: Option<&'a str>,
    pub available_model_ids: Option<&'a [String]>,
}

/// Provider-owned interpretation of extension fields from a stored credential.
/// The host remains responsible for loading the credential envelope and secret.
#[derive(Clone, Default)]
pub struct GitHubCopilotStoredMetadata {
    enterprise_domain: Option<String>,
    available_model_ids: Option<Vec<String>>,
    available_classifier_model_ids: Option<Vec<String>>,
}

impl GitHubCopilotStoredMetadata {
    pub fn from_extensions(
        oauth: bool,
        fields: &BTreeMap<String, Arc<serde_json::value::RawValue>>,
    ) -> Self {
        let enterprise_domain = fields
            .get("enterpriseUrl")
            .and_then(|value| serde_json::from_str::<String>(value.get()).ok());
        // An empty OAuth catalog excludes every model; absent or malformed data
        // leaves the catalog unfiltered, as does any API-key credential.
        let parse_ids = |key: &str| {
            oauth
                .then(|| {
                    fields
                        .get(key)
                        .and_then(|value| serde_json::from_str::<Vec<String>>(value.get()).ok())
                })
                .flatten()
        };
        let available_model_ids = parse_ids("availableModelIds");
        let available_classifier_model_ids = parse_ids("availableClassifierModelIds");
        Self {
            enterprise_domain,
            available_model_ids,
            available_classifier_model_ids,
        }
    }

    pub fn credential<'a>(&'a self, token: &'a str) -> GitHubCopilotStoredCredential<'a> {
        GitHubCopilotStoredCredential {
            token,
            enterprise_domain: self.enterprise_domain.as_deref(),
            available_model_ids: self.available_model_ids.as_deref(),
        }
    }
}

pub struct GitHubCopilotPlugin {
    provider: Arc<dyn Provider>,
}

impl GitHubCopilotPlugin {
    pub fn with_credential_source(
        mut self,
        source: Arc<dyn pi_provider::CredentialSource>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        self.provider = Arc::new(pi_provider::CredentialProvider::new(
            self.provider,
            source,
            move |value| {
                let metadata = value.map(|credential| {
                    GitHubCopilotStoredMetadata::from_extensions(
                        credential.kind == pi_provider::CredentialKind::OAuth,
                        &credential.metadata,
                    )
                });
                Ok(Arc::new(
                    GitHubCopilotProvider::with_transport(
                        value.map(|value| value.secret.clone()),
                        value
                            .and_then(|value| value.metadata.get("enterpriseUrl"))
                            .and_then(|value| serde_json::from_str(value.get()).ok()),
                        Arc::clone(&transport),
                    )?
                    .with_available_model_ids(
                        metadata
                            .as_ref()
                            .and_then(|m| m.available_model_ids.clone())
                            .map(|ids| ids.into_iter().collect()),
                    )
                    .with_available_classifier_model_ids(
                        metadata
                            .and_then(|m| m.available_classifier_model_ids)
                            .map(|ids| ids.into_iter().collect()),
                    ),
                ))
            },
        ));
        self
    }

    pub fn discover() -> Result<Self, ProviderError> {
        Self::from_stored(None)
    }

    pub fn from_stored(stored: Option<(&str, Option<&str>)>) -> Result<Self, ProviderError> {
        Self::from_stored_with_transport(stored, Arc::new(ReqwestTransport::new()))
    }

    pub fn from_stored_with_transport(
        stored: Option<(&str, Option<&str>)>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        Self::from_stored_catalog_with_transport(
            stored.map(|(token, enterprise_domain)| GitHubCopilotStoredCredential {
                token,
                enterprise_domain,
                available_model_ids: None,
            }),
            transport,
        )
    }

    pub fn from_stored_catalog_with_transport(
        stored: Option<GitHubCopilotStoredCredential<'_>>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        let stored_token = stored.map(|stored| stored.token);
        let stored_domain = stored.and_then(|stored| stored.enterprise_domain);
        let stored_models = stored.and_then(|stored| stored.available_model_ids);
        let environment_token = env("COPILOT_GITHUB_TOKEN");
        let token = environment_token
            .clone()
            .or_else(|| stored_token.map(str::to_string));
        let enterprise_domain =
            env("GITHUB_COPILOT_ENTERPRISE_DOMAIN").or_else(|| stored_domain.map(str::to_string));
        let available_model_ids = environment_token
            .is_none()
            .then(|| stored_models.map(|models| models.iter().cloned().collect::<BTreeSet<_>>()));
        Self::new_with_catalog_and_transport(
            token,
            enterprise_domain,
            available_model_ids.flatten(),
            transport,
        )
    }

    pub fn new_with_transport(
        token: Option<String>,
        enterprise_domain: Option<String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        Self::new_with_catalog_and_transport(token, enterprise_domain, None, transport)
    }

    pub fn new_with_catalog_and_transport(
        token: Option<String>,
        enterprise_domain: Option<String>,
        available_model_ids: Option<BTreeSet<String>>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        Ok(Self {
            provider: Arc::new(
                GitHubCopilotProvider::with_transport(token, enterprise_domain, transport)?
                    .with_available_model_ids(available_model_ids),
            ),
        })
    }

    fn models(&self) -> Vec<pi_core::ModelSpec> {
        github_copilot_models()
    }
}

#[pi_plugin::provider_plugin]
impl ProviderPlugin for GitHubCopilotPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("github-copilot-provider")
    }

    fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_provider(self.provider.clone())?;
        for model in self.models() {
            context.register_model(model)?;
        }
        Ok(())
    }
}

pub struct GitHubCopilotProvider {
    available_model_ids: Option<BTreeSet<String>>,
    available_classifier_model_ids: Option<BTreeSet<String>>,
    token: Option<String>,
    enterprise_domain: Option<String>,
    transport: Arc<dyn HttpTransport>,
}

impl GitHubCopilotProvider {
    pub fn new(
        token: Option<String>,
        enterprise_domain: Option<String>,
    ) -> Result<Self, ProviderError> {
        Self::with_transport(token, enterprise_domain, Arc::new(ReqwestTransport::new()))
    }

    pub fn with_transport(
        token: Option<String>,
        enterprise_domain: Option<String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        if token
            .as_deref()
            .is_some_and(|token| token.trim().is_empty() || token.contains(['\r', '\n']))
        {
            return Err(ProviderError::Failure(
                "invalid GitHub Copilot token".to_string(),
            ));
        }
        let enterprise_domain = enterprise_domain
            .as_deref()
            .map(normalize_enterprise_domain)
            .transpose()
            .map_err(ProviderError::Failure)?
            .flatten();
        Ok(Self {
            available_model_ids: None,
            available_classifier_model_ids: None,
            token,
            enterprise_domain,
            transport,
        })
    }

    fn with_available_model_ids(mut self, ids: Option<BTreeSet<String>>) -> Self {
        self.available_model_ids = ids;
        self
    }

    fn with_available_classifier_model_ids(mut self, ids: Option<BTreeSet<String>>) -> Self {
        self.available_classifier_model_ids = ids;
        self
    }

    fn base_url(&self, token: &str) -> String {
        base_url_from_token(token)
            .or_else(|| {
                self.enterprise_domain
                    .as_ref()
                    .map(|domain| format!("https://copilot-api.{domain}"))
            })
            .unwrap_or_else(|| COPILOT_BASE_URL.to_string())
    }
}

#[async_trait]
impl Provider for GitHubCopilotProvider {
    fn id(&self) -> ProviderId {
        ProviderId::new(GITHUB_COPILOT_PROVIDER_ID)
    }

    fn name(&self) -> String {
        "GitHub Copilot".to_string()
    }

    fn availability(&self) -> ProviderAvailability {
        if self.token.is_some() {
            ProviderAvailability::Available
        } else {
            ProviderAvailability::MissingCredentials
        }
    }

    fn model_availability(&self, model: &pi_core::AnyModelSpec) -> ProviderAvailability {
        let disallowed = match model.model_type() {
            pi_core::ModelType::Chat => self
                .available_model_ids
                .as_ref()
                .is_some_and(|ids| !ids.contains(model.id().as_str())),
            pi_core::ModelType::Classifier => self
                .available_classifier_model_ids
                .as_ref()
                .is_some_and(|ids| !ids.contains(model.id().as_str())),
            pi_core::ModelType::Image => false,
        };
        if disallowed {
            ProviderAvailability::MissingCredentials
        } else {
            self.availability()
        }
    }

    async fn stream(
        &self,
        mut request: ProviderRequest,
        context: ProviderCallContext,
        signal: AbortSignal,
    ) -> Result<ProviderStream, ProviderError> {
        let token = self.token.as_deref().ok_or_else(|| {
            ProviderError::Failure(
                "GitHub Copilot requires COPILOT_GITHUB_TOKEN or stored OAuth credentials"
                    .to_string(),
            )
        })?;
        let mut model = request
            .model_spec
            .clone()
            .or_else(|| {
                github_copilot_models()
                    .into_iter()
                    .find(|model| model.id == request.model)
            })
            .ok_or_else(|| {
                ProviderError::Failure(format!(
                    "GitHub Copilot has no protocol metadata for model {}",
                    request.model
                ))
            })?;
        // Preserve custom baseUrl overrides (e.g. from models.json); only substitute token/enterprise
        // endpoint when the model uses no baseUrl or the built-in default Copilot URL.
        let base_url = match model.base_url.as_deref() {
            Some(custom)
                if !custom.trim().is_empty()
                    && custom.trim_end_matches('/') != COPILOT_BASE_URL =>
            {
                custom.to_string()
            }
            _ => self.base_url(token),
        };
        model.base_url = Some(base_url.clone());
        let api = model.api.clone();
        request.model_spec = Some(model);
        apply_copilot_headers(&mut request, token);

        match api.as_str() {
            OPENAI_COMPLETIONS_API => {
                let provider = OpenAiCompatibleProvider::with_transport(
                    OpenAiCompatibleConfig::without_api_key(base_url)
                        .provider_id(GITHUB_COPILOT_PROVIDER_ID),
                    Arc::clone(&self.transport),
                )?;
                provider.stream(request, context, signal).await
            }
            OPENAI_RESPONSES_API => {
                let provider = OpenAiResponsesCompatibleProvider::with_transport(
                    OpenAiCompatibleConfig::without_api_key(base_url)
                        .provider_id(GITHUB_COPILOT_PROVIDER_ID),
                    Arc::clone(&self.transport),
                )?;
                provider.stream(request, context, signal).await
            }
            ANTHROPIC_MESSAGES_API => {
                let provider = AnthropicCompatibleProvider::with_transport(
                    AnthropicCompatibleConfig::without_api_key(base_url)
                        .provider_id(GITHUB_COPILOT_PROVIDER_ID),
                    Arc::clone(&self.transport),
                )?;
                provider.stream(request, context, signal).await
            }
            _ => Err(ProviderError::Failure(format!(
                "GitHub Copilot does not implement model API {api:?}"
            ))),
        }
    }
}

fn apply_copilot_headers(request: &mut ProviderRequest, token: &str) {
    let initiator = match request
        .messages
        .iter()
        .rev()
        .find(|message| !matches!(message, Message::System(_)))
    {
        Some(Message::System(_) | Message::User(_) | Message::Custom(_)) | None => "user",
        Some(Message::Assistant(_) | Message::ToolResult(_)) => "agent",
    };
    let has_images = request.messages.iter().any(|message| match message {
        Message::User(message) => message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image(_))),
        Message::ToolResult(message) => message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image(_))),
        Message::Custom(message) => message
            .content
            .clone()
            .into_blocks()
            .iter()
            .any(|block| matches!(block, ContentBlock::Image(_))),
        Message::System(_) | Message::Assistant(_) => false,
    });
    let mut headers = BTreeMap::new();
    for (name, value) in [
        ("Authorization", format!("Bearer {token}")),
        ("User-Agent", "GitHubCopilotChat/0.35.0".to_string()),
        ("Editor-Version", "vscode/1.107.0".to_string()),
        ("Editor-Plugin-Version", "copilot-chat/0.35.0".to_string()),
        ("Copilot-Integration-Id", "vscode-chat".to_string()),
        ("X-Initiator", initiator.to_string()),
        ("Openai-Intent", "conversation-edits".to_string()),
    ] {
        insert_header(&mut headers, name, value);
    }
    if has_images {
        insert_header(&mut headers, "Copilot-Vision-Request", "true");
    }
    // Caller / models.json headers take precedence over Copilot defaults.
    for (name, value) in std::mem::take(&mut request.headers) {
        insert_header(&mut headers, name, value);
    }
    request.headers = headers;
}

fn base_url_from_token(token: &str) -> Option<String> {
    let proxy_host = token
        .split(';')
        .find_map(|part| part.trim().strip_prefix("proxy-ep="))?;
    let api_host = proxy_host.strip_prefix("proxy.").unwrap_or(proxy_host);
    let url = Url::parse(&format!("https://api.{api_host}")).ok()?;
    let host = url.host_str()?;
    if url.scheme() != "https"
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !host.ends_with(".githubcopilot.com")
    {
        return None;
    }
    Some(format!("https://{host}"))
}

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use futures::{StreamExt, stream};
    use pi_core::{AbortHandle, ModelId, ThinkingLevel};
    use pi_provider::{HttpResponse, TransportError};
    use serde_json::Value;

    use super::*;

    #[test]
    fn token_proxy_endpoint_is_validated_and_normalized() {
        assert_eq!(
            base_url_from_token("tid=1;proxy-ep=proxy.individual.githubcopilot.com;exp=1"),
            Some("https://api.individual.githubcopilot.com".to_string())
        );
        assert_eq!(base_url_from_token("proxy-ep=evil.example"), None);
    }

    #[test]
    fn oauth_account_catalog_filters_availability_not_registered_models() {
        let plugin = GitHubCopilotPlugin::new_with_catalog_and_transport(
            Some("token".to_string()),
            None,
            Some(BTreeSet::from(["gemini-3.8-flash".to_string()])),
            Arc::new(ReqwestTransport::new()),
        )
        .unwrap();
        let models = plugin.models();
        assert_eq!(models, github_copilot_models());
        let available: Vec<_> = models
            .into_iter()
            .filter(|model| {
                plugin
                    .provider
                    .model_availability(&pi_core::AnyModelSpec::Chat(model.clone()))
                    .is_available()
            })
            .collect();
        assert_eq!(available.len(), 1);
        assert_eq!(available[0].id.as_str(), "gemini-3.8-flash");
    }

    #[test]
    fn stored_metadata_only_filters_valid_oauth_catalogs() {
        for (fields, oauth, expected) in [
            (serde_json::json!({}), true, None),
            (serde_json::json!({"availableModelIds": null}), true, None),
            (
                serde_json::json!({"availableModelIds": "gemini-3.8-flash"}),
                true,
                None,
            ),
            (
                serde_json::json!({"availableModelIds": ["gemini-3.8-flash", 1]}),
                true,
                None,
            ),
            (
                serde_json::json!({"availableModelIds": []}),
                true,
                Some(vec![]),
            ),
            (
                serde_json::json!({"availableModelIds": ["gemini-3.8-flash"]}),
                true,
                Some(vec!["gemini-3.8-flash".to_string()]),
            ),
            (serde_json::json!({"availableModelIds": []}), false, None),
        ] {
            let fields = serde_json::from_value(fields).unwrap();
            let metadata = GitHubCopilotStoredMetadata::from_extensions(oauth, &fields);
            assert_eq!(
                metadata.credential("token").available_model_ids,
                expected.as_deref()
            );
        }
    }

    #[test]
    fn stored_metadata_preserves_enterprise_domain_without_decoding_the_auth_envelope() {
        for oauth in [false, true] {
            let fields = serde_json::from_value(serde_json::json!({
                "enterpriseUrl": "https://github.example.com",
                "unknown": {"retainedByHost": true},
            }))
            .unwrap();
            let metadata = GitHubCopilotStoredMetadata::from_extensions(oauth, &fields);
            let credential = metadata.credential("stored-token");
            assert_eq!(credential.token, "stored-token");
            assert_eq!(
                credential.enterprise_domain,
                Some("https://github.example.com")
            );
        }
        let fields = serde_json::from_value(serde_json::json!({"enterpriseUrl": 1})).unwrap();
        assert!(
            GitHubCopilotStoredMetadata::from_extensions(true, &fields)
                .credential("token")
                .enterprise_domain
                .is_none()
        );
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
                    b"data: {\"id\":\"response-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                        .to_vec(),
                )])),
            })
        }
    }

    #[tokio::test]
    async fn wrapper_routes_protocol_and_adds_required_dynamic_headers() {
        let capture = Arc::new(Mutex::new(Capture::default()));
        let provider = GitHubCopilotProvider::with_transport(
            Some("tid=1;proxy-ep=proxy.individual.githubcopilot.com;exp=1".to_string()),
            None,
            Arc::new(CapturingTransport(Arc::clone(&capture))),
        )
        .unwrap();
        let model = github_copilot_models()
            .into_iter()
            .find(|model| model.id.as_str() == "gemini-3.8-flash")
            .unwrap();
        let request = ProviderRequest {
            model: ModelId::new("gemini-3.8-flash"),
            model_spec: Some(model),
            system_prompt: "system".to_string(),
            messages: Vec::new(),
            tools: Vec::new(),
            thinking_level: ThinkingLevel::Off,
            thinking_budgets: None,
            max_output_tokens: Some(100),
            cache_retention: None,
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: None,
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let (_, signal) = AbortHandle::new();
        let events = provider
            .stream(
                request,
                ProviderCallContext::without_plugins(
                    ProviderId::new(GITHUB_COPILOT_PROVIDER_ID),
                    ModelId::new("gemini-3.8-flash"),
                ),
                signal,
            )
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert!(events.iter().all(Result::is_ok));
        let capture = capture.lock().unwrap();
        assert_eq!(capture.url, format!("{COPILOT_BASE_URL}/chat/completions"));
        assert_eq!(capture.headers["X-Initiator"], "user");
        assert_eq!(capture.headers["Openai-Intent"], "conversation-edits");
        assert!(capture.headers["Authorization"].starts_with("Bearer tid=1"));
        assert_eq!(capture.body["model"], "gemini-3.8-flash");
    }

    #[tokio::test]
    async fn custom_base_url_and_caller_headers_take_precedence() {
        let capture = Arc::new(Mutex::new(Capture::default()));
        let provider = GitHubCopilotProvider::with_transport(
            Some("tid=1;proxy-ep=proxy.individual.githubcopilot.com;exp=1".to_string()),
            None,
            Arc::new(CapturingTransport(Arc::clone(&capture))),
        )
        .unwrap();
        let mut model = github_copilot_models()
            .into_iter()
            .find(|model| model.id.as_str() == "gemini-3.8-flash")
            .unwrap();
        model.base_url = Some("https://copilot-proxy.example/v1".into());
        let request = ProviderRequest {
            model: ModelId::new("gemini-3.8-flash"),
            model_spec: Some(model),
            system_prompt: String::new(),
            messages: Vec::new(),
            tools: Vec::new(),
            thinking_level: ThinkingLevel::Off,
            thinking_budgets: None,
            max_output_tokens: Some(100),
            cache_retention: None,
            headers: BTreeMap::from([("User-Agent".into(), "custom-agent/1.0".into())]),
            sampling_params: BTreeMap::new(),
            session_id: None,
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let _ = provider
            .stream(
                request,
                ProviderCallContext::without_plugins(
                    ProviderId::new(GITHUB_COPILOT_PROVIDER_ID),
                    ModelId::new("gemini-3.8-flash"),
                ),
                AbortHandle::new().1,
            )
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        let capture = capture.lock().unwrap();
        assert_eq!(
            capture.url,
            "https://copilot-proxy.example/v1/chat/completions"
        );
        assert_eq!(capture.headers["User-Agent"], "custom-agent/1.0");
    }
}
