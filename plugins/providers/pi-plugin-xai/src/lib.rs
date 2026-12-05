mod oauth;

use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{AbortSignal, ModelSpec, PluginId, ProviderId};
use pi_plugin::{
    Provider, ProviderAvailability, ProviderCallContext, ProviderError, ProviderPlugin,
    ProviderRegisterContext, ProviderRequest, ProviderStream,
};
use pi_plugin_openai::{OpenAiCompatibleConfig, OpenAiResponsesCompatibleProvider};
use pi_provider::{HttpTransport, ReqwestTransport};

pub use oauth::{
    DeviceAuthorization, OAuthCredential, poll_device_authorization, refresh,
    start_device_authorization,
};

const PROVIDER_ID: &str = "xai";
const BASE_URL: &str = "https://api.x.ai/v1";

/// Built-in xAI Responses provider and current Pi-compatible Grok catalog.
pub struct XAiPlugin {
    provider: Arc<dyn Provider>,
}

impl XAiPlugin {
    pub fn with_credential_source(
        mut self,
        source: Arc<dyn pi_provider::CredentialSource>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        self.provider = Arc::new(pi_provider::CredentialProvider::new(
            self.provider,
            source,
            move |value| {
                Ok(Arc::new(XAiProvider::with_transport(
                    value.map(|value| value.secret.clone()),
                    Arc::clone(&transport),
                )))
            },
        ));
        self
    }

    pub fn discover() -> Self {
        Self::from_stored(None)
    }

    pub fn from_stored(api_key: Option<String>) -> Self {
        Self::from_stored_with_transport(api_key, Arc::new(ReqwestTransport::new()))
    }

    pub fn from_stored_with_transport(
        api_key: Option<String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        Self {
            provider: Arc::new(XAiProvider::with_transport(
                env("XAI_API_KEY").or(api_key),
                transport,
            )),
        }
    }

    pub fn new(api_key: Option<String>) -> Self {
        Self::new_with_transport(api_key, Arc::new(ReqwestTransport::new()))
    }

    pub fn new_with_transport(api_key: Option<String>, transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            provider: Arc::new(XAiProvider::with_transport(api_key, transport)),
        }
    }
}

#[pi_plugin::provider_plugin]
impl ProviderPlugin for XAiPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("xai-provider")
    }

    fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_provider(self.provider.clone())?;
        for model in xai_models() {
            context.register_model(model)?;
        }
        Ok(())
    }
}

pub struct XAiProvider {
    api_key: Option<String>,
    transport: Arc<dyn HttpTransport>,
}

impl XAiProvider {
    pub fn new(api_key: Option<String>) -> Self {
        Self::with_transport(api_key, Arc::new(ReqwestTransport::new()))
    }

    pub fn with_transport(api_key: Option<String>, transport: Arc<dyn HttpTransport>) -> Self {
        Self { api_key, transport }
    }
}

#[async_trait]
impl Provider for XAiProvider {
    fn id(&self) -> ProviderId {
        ProviderId::new(PROVIDER_ID)
    }

    fn availability(&self) -> ProviderAvailability {
        if self.api_key.is_some() {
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
        let key = self
            .api_key
            .as_deref()
            .ok_or_else(|| ProviderError::Failure("xAI requires XAI_API_KEY".to_string()))?;
        if key.contains(['\r', '\n']) {
            return Err(ProviderError::Failure("invalid xAI API key".to_string()));
        }
        let base_url = request
            .model_spec
            .as_ref()
            .and_then(|model| model.base_url.as_deref())
            .unwrap_or(BASE_URL);
        let config = OpenAiCompatibleConfig::new(base_url, key)
            .provider_id(PROVIDER_ID)
            .header("User-Agent", "pi-rs");
        let delegate =
            OpenAiResponsesCompatibleProvider::with_transport(config, Arc::clone(&self.transport))?;
        delegate.stream(request, context, signal).await
    }
}

pub fn xai_models() -> Vec<ModelSpec> {
    serde_json::from_str(include_str!("data/xai.json")).expect("checked-in xai catalog")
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

    use pi_core::{AbortHandle, Message, ModelId, ThinkingLevel, UserMessage};
    use pi_provider::{HttpResponse, TransportError};
    use serde_json::Value;

    use super::*;

    #[derive(Default)]
    struct Capture {
        url: String,
        headers: BTreeMap<String, String>,
        body: Option<Value>,
    }

    #[derive(Default)]
    struct CapturingTransport(Mutex<Capture>);

    #[async_trait]
    impl HttpTransport for CapturingTransport {
        async fn post_json(
            &self,
            url: &str,
            headers: &BTreeMap<String, String>,
            body: &Arc<serde_json::value::RawValue>,
            _: AbortSignal,
        ) -> Result<HttpResponse, TransportError> {
            *self.0.lock().unwrap() = Capture {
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

    #[test]
    fn current_catalog_has_pi_reasoning_levels_and_limits() {
        let models = xai_models();
        let grok = models
            .iter()
            .find(|model| model.id == ModelId::new("grok-4.6"))
            .unwrap();
        assert_eq!(grok.context_window, 500_000);
        assert_eq!(grok.max_tokens, 500_000);
        assert_eq!(grok.thinking_level_map["xhigh"].as_deref(), Some("xhigh"));
        assert_eq!(grok.thinking_level_map["off"], None);
    }

    #[tokio::test]
    async fn payload_uses_xai_responses_shape() {
        let transport = Arc::new(CapturingTransport::default());
        let provider = XAiProvider::with_transport(Some("xai-key".into()), transport.clone());
        let request = ProviderRequest {
            model: ModelId::new("grok-4.6"),
            model_spec: xai_models()
                .into_iter()
                .find(|model| model.id == ModelId::new("grok-4.6")),
            system_prompt: "system".to_string(),
            messages: vec![Message::User(UserMessage::text("hello", 0))],
            tools: Vec::new(),
            thinking_level: ThinkingLevel::XHigh,
            thinking_budgets: None,
            max_output_tokens: Some(8),
            cache_retention: None,
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: Some("xai-sess".into()),
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let _ = provider
            .stream(
                request,
                ProviderCallContext::without_plugins("xai".into(), "grok-4.6".into()),
                AbortHandle::new().1,
            )
            .await
            .unwrap();
        let captured = transport.0.lock().unwrap();
        let payload = captured.body.as_ref().unwrap();
        assert_eq!(captured.url, "https://api.x.ai/v1/responses");
        assert_eq!(captured.headers["Authorization"], "Bearer xai-key");
        assert_eq!(payload["input"][0]["role"], "developer");
        assert_eq!(payload["reasoning"]["effort"], "xhigh");
        assert_eq!(payload["include"][0], "reasoning.encrypted_content");
        assert_eq!(payload["max_output_tokens"], 16);
        assert!(payload.get("parallel_tool_calls").is_none());
    }
}
