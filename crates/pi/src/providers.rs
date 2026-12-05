//! Rig-style programmable LLM provider clients and multi-provider routing catalog.
//!
//! All `Client::new(...)` and `Client::builder()` constructors are pure and isolated:
//! they read no disk files and no ambient OS environment variables unless `Client::from_env()`
//! (or `CatalogBuilder::with_process_env()`) is called explicitly.

use std::sync::Arc;

use pi_core::{ModelId, ModelSelection, ProviderId};
use pi_plugin::ProviderPlugin;
#[cfg(any(feature = "anthropic", feature = "openai"))]
use pi_provider::{HttpTransport, ReqwestTransport, ReqwestTransportConfig};

use crate::agent::AgentBuilder;
#[cfg(any(
    feature = "anthropic",
    feature = "openai",
    feature = "google",
    feature = "openrouter"
))]
use crate::error::PiError;

#[cfg(any(feature = "anthropic", feature = "openai"))]
fn build_transport(
    transport: Option<Arc<dyn HttpTransport>>,
    config: Option<ReqwestTransportConfig>,
) -> Result<Arc<dyn HttpTransport>, PiError> {
    match transport {
        Some(custom) => Ok(custom),
        None => match config {
            Some(cfg) => ReqwestTransport::with_config(cfg)
                .map(|client| Arc::new(client) as Arc<dyn HttpTransport>)
                .map_err(|error| PiError::Configuration(error.to_string())),
            None => Ok(Arc::new(ReqwestTransport::new())),
        },
    }
}

#[cfg(any(
    feature = "anthropic",
    feature = "openai",
    feature = "google",
    feature = "openrouter"
))]
fn read_nonempty_env(var: &'static str) -> Result<String, PiError> {
    std::env::var(var)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or(PiError::MissingEnvironmentVariable(var))
}

/// Generic single-provider client wrapping any [`ProviderPlugin`] factory.
#[derive(Clone)]
pub struct CustomClient {
    provider_id: ProviderId,
    factory: Arc<dyn Fn() -> Result<Arc<dyn ProviderPlugin>, String> + Send + Sync>,
}

impl CustomClient {
    pub fn new<F, P>(provider_id: impl Into<ProviderId>, factory: F) -> Self
    where
        F: Fn() -> P + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
    {
        Self {
            provider_id: provider_id.into(),
            factory: Arc::new(move || Ok(Arc::new(factory()) as Arc<dyn ProviderPlugin>)),
        }
    }

    pub fn agent(&self, model: impl Into<ModelId>) -> AgentBuilder {
        let factory = Arc::clone(&self.factory);
        AgentBuilder::new(ModelSelection::new(self.provider_id.clone(), model))
            .with_harness_transform(move |builder| builder.try_provider_arc(move || factory()))
    }
}

#[cfg(feature = "anthropic")]
pub mod anthropic {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use pi_core::{ModelId, ModelSelection, PluginId, ProviderId};
    use pi_plugin::{Provider, ProviderPlugin, ProviderRegisterContext};
    use pi_plugin_anthropic::{
        AnthropicCompatibleConfig, AnthropicCompatibleProvider, AnthropicPlugin,
    };
    use pi_provider::{HttpTransport, ReqwestTransportConfig};

    use super::{build_transport, read_nonempty_env};
    use crate::agent::AgentBuilder;
    use crate::error::PiError;

    pub const CLAUDE_SONNET_4_5: &str = "claude-sonnet-4-5";
    pub const CLAUDE_OPUS_4_5: &str = "claude-opus-4-5";
    pub const CLAUDE_HAIKU_4_5: &str = "claude-haiku-4-5";

    struct CustomEndpointAnthropicPlugin {
        provider: Arc<dyn Provider>,
    }

    #[pi_plugin::provider_plugin]
    impl ProviderPlugin for CustomEndpointAnthropicPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("anthropic-custom-endpoint-provider")
        }

        fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
            context.register_provider(Arc::clone(&self.provider))
        }
    }

    /// Pure programmable Anthropic Messages API client.
    #[derive(Clone)]
    pub struct Client {
        factory: Arc<dyn Fn() -> Result<Arc<dyn ProviderPlugin>, String> + Send + Sync>,
    }

    impl Client {
        /// Creates an isolated Anthropic client with an explicit API key (zero disk, zero env).
        pub fn new(api_key: impl Into<String>) -> Self {
            let api_key = api_key.into();
            let transport: Arc<dyn HttpTransport> = Arc::new(pi_provider::ReqwestTransport::new());
            Self {
                factory: Arc::new(move || {
                    Ok(Arc::new(AnthropicPlugin::with_api_key_and_transport(
                        api_key.clone(),
                        Arc::clone(&transport),
                    )) as Arc<dyn ProviderPlugin>)
                }),
            }
        }

        /// Explicitly reads `ANTHROPIC_API_KEY` (or `ANTHROPIC_AUTH_TOKEN` / `ANTHROPIC_OAUTH_TOKEN`)
        /// from process environment variables.
        pub fn from_env() -> Result<Self, PiError> {
            if let Ok(token) = read_nonempty_env("ANTHROPIC_OAUTH_TOKEN") {
                let transport: Arc<dyn HttpTransport> =
                    Arc::new(pi_provider::ReqwestTransport::new());
                return Ok(Self {
                    factory: Arc::new(move || {
                        Ok(Arc::new(AnthropicPlugin::new_isolated_with_transport(
                            Some((token.as_str(), true)),
                            Arc::clone(&transport),
                        )) as Arc<dyn ProviderPlugin>)
                    }),
                });
            }
            if let Ok(token) = read_nonempty_env("ANTHROPIC_AUTH_TOKEN") {
                return Ok(Self::new(token));
            }
            Ok(Self::new(read_nonempty_env("ANTHROPIC_API_KEY")?))
        }

        pub fn builder() -> ClientBuilder {
            ClientBuilder::default()
        }

        pub fn agent(&self, model: impl Into<ModelId>) -> AgentBuilder {
            let factory = Arc::clone(&self.factory);
            AgentBuilder::new(ModelSelection::new("anthropic", model))
                .with_harness_transform(move |builder| builder.try_provider_arc(move || factory()))
        }
    }

    #[derive(Default)]
    pub struct ClientBuilder {
        api_key: Option<String>,
        base_url: Option<String>,
        headers: BTreeMap<String, String>,
        transport: Option<Arc<dyn HttpTransport>>,
        transport_config: Option<ReqwestTransportConfig>,
    }

    impl ClientBuilder {
        pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
            self.api_key = Some(api_key.into());
            self
        }

        pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
            self.base_url = Some(base_url.into());
            self
        }

        pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
            self.headers.insert(name.into(), value.into());
            self
        }

        pub fn transport(mut self, transport: Arc<dyn HttpTransport>) -> Self {
            self.transport = Some(transport);
            self
        }

        pub fn transport_config(mut self, config: ReqwestTransportConfig) -> Self {
            self.transport_config = Some(config);
            self
        }

        pub fn build(self) -> Result<Client, PiError> {
            let transport = build_transport(self.transport, self.transport_config)?;
            if let Some(base_url) = self.base_url {
                let mut config = match self.api_key {
                    Some(key) => AnthropicCompatibleConfig::new(base_url, key),
                    None => AnthropicCompatibleConfig::without_api_key(base_url),
                }
                .provider_id(ProviderId::new("anthropic"));
                config.headers = self.headers;
                let provider =
                    AnthropicCompatibleProvider::with_transport(config, Arc::clone(&transport))?;
                let shared: Arc<dyn Provider> = Arc::new(provider);
                Ok(Client {
                    factory: Arc::new(move || {
                        Ok(Arc::new(CustomEndpointAnthropicPlugin {
                            provider: Arc::clone(&shared),
                        }) as Arc<dyn ProviderPlugin>)
                    }),
                })
            } else {
                let api_key = self.api_key;
                Ok(Client {
                    factory: Arc::new(move || {
                        Ok(Arc::new(AnthropicPlugin::new_isolated_with_transport(
                            api_key.as_deref().map(|key| (key, false)),
                            Arc::clone(&transport),
                        )) as Arc<dyn ProviderPlugin>)
                    }),
                })
            }
        }
    }
}

#[cfg(feature = "openai")]
pub mod openai {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use pi_core::{ModelId, ModelSelection, PluginId};
    use pi_plugin::{Provider, ProviderPlugin, ProviderRegisterContext};
    use pi_plugin_openai::{
        OpenAiCompatibleConfig, OpenAiResponsesCompatibleProvider, openai_models,
    };
    use pi_provider::{HttpTransport, ReqwestTransportConfig};

    use super::{build_transport, read_nonempty_env};
    use crate::agent::AgentBuilder;
    use crate::error::PiError;

    pub const GPT_5: &str = "gpt-5";
    pub const GPT_5_MINI: &str = "gpt-5-mini";
    pub const GPT_4_1: &str = "gpt-4.1";

    struct IsolatedOpenAiPlugin {
        provider: Arc<dyn Provider>,
    }

    #[pi_plugin::provider_plugin]
    impl ProviderPlugin for IsolatedOpenAiPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("openai-provider")
        }

        fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
            context.register_provider(Arc::clone(&self.provider))?;
            for model in openai_models() {
                context.register_model(model)?;
            }
            Ok(())
        }
    }

    /// Pure programmable OpenAI Responses API client.
    #[derive(Clone)]
    pub struct Client {
        factory: Arc<dyn Fn() -> Result<Arc<dyn ProviderPlugin>, String> + Send + Sync>,
    }

    impl Client {
        /// Creates an isolated OpenAI client with an explicit API key (zero disk, zero env).
        pub fn new(api_key: impl Into<String>) -> Self {
            Self::builder()
                .api_key(api_key)
                .build()
                .expect("default OpenAI endpoint configuration is valid")
        }

        /// Explicitly reads `OPENAI_API_KEY` from process environment variables.
        pub fn from_env() -> Result<Self, PiError> {
            Self::builder()
                .api_key(read_nonempty_env("OPENAI_API_KEY")?)
                .build()
        }

        pub fn builder() -> ClientBuilder {
            ClientBuilder::default()
        }

        pub fn agent(&self, model: impl Into<ModelId>) -> AgentBuilder {
            let factory = Arc::clone(&self.factory);
            AgentBuilder::new(ModelSelection::new("openai", model))
                .with_harness_transform(move |builder| builder.try_provider_arc(move || factory()))
        }
    }

    #[derive(Default)]
    pub struct ClientBuilder {
        api_key: Option<String>,
        base_url: Option<String>,
        headers: BTreeMap<String, String>,
        transport: Option<Arc<dyn HttpTransport>>,
        transport_config: Option<ReqwestTransportConfig>,
    }

    impl ClientBuilder {
        pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
            self.api_key = Some(api_key.into());
            self
        }

        pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
            self.base_url = Some(base_url.into());
            self
        }

        pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
            self.headers.insert(name.into(), value.into());
            self
        }

        pub fn transport(mut self, transport: Arc<dyn HttpTransport>) -> Self {
            self.transport = Some(transport);
            self
        }

        pub fn transport_config(mut self, config: ReqwestTransportConfig) -> Self {
            self.transport_config = Some(config);
            self
        }

        pub fn build(self) -> Result<Client, PiError> {
            let transport = build_transport(self.transport, self.transport_config)?;
            let base_url = self
                .base_url
                .unwrap_or_else(|| "https://api.openai.com/v1".to_owned());
            let mut config = match self.api_key {
                Some(key) => OpenAiCompatibleConfig::new(base_url, key),
                None => OpenAiCompatibleConfig::without_api_key(base_url),
            }
            .provider_id("openai");
            for (name, value) in self.headers {
                config = config.header(name, value);
            }
            let provider = OpenAiResponsesCompatibleProvider::with_transport(config, transport)?;
            let shared: Arc<dyn Provider> = Arc::new(provider);
            Ok(Client {
                factory: Arc::new(move || {
                    Ok(Arc::new(IsolatedOpenAiPlugin {
                        provider: Arc::clone(&shared),
                    }) as Arc<dyn ProviderPlugin>)
                }),
            })
        }
    }
}

#[cfg(feature = "openai")]
pub mod openai_compatible {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use pi_core::{ModelId, ModelSelection, ProviderId};
    use pi_plugin::ProviderPlugin;
    use pi_plugin_openai::{OpenAiCompatibleConfig, OpenAiCompatiblePlugin};
    use pi_provider::{HttpTransport, ReqwestTransportConfig};

    use super::build_transport;
    use crate::agent::AgentBuilder;
    use crate::error::PiError;

    /// Pure programmable OpenAI Chat Completions compatible client (Ollama, vLLM, DeepSeek, internal gateways).
    #[derive(Clone)]
    pub struct Client {
        provider_id: ProviderId,
        factory: Arc<dyn Fn() -> Result<Arc<dyn ProviderPlugin>, String> + Send + Sync>,
    }

    impl Client {
        pub fn new(
            base_url: impl Into<String>,
            api_key: impl Into<String>,
        ) -> Result<Self, PiError> {
            Self::builder(base_url).api_key(api_key).build()
        }

        /// Connects to a local or unauthenticated OpenAI-compatible server (such as Ollama).
        pub fn without_api_key(base_url: impl Into<String>) -> Result<Self, PiError> {
            Self::builder(base_url).build()
        }

        pub fn builder(base_url: impl Into<String>) -> ClientBuilder {
            ClientBuilder {
                provider_id: ProviderId::new("openai-compatible"),
                base_url: base_url.into(),
                api_key: None,
                headers: BTreeMap::new(),
                transport: None,
                transport_config: None,
            }
        }

        pub fn agent(&self, model: impl Into<ModelId>) -> AgentBuilder {
            let factory = Arc::clone(&self.factory);
            AgentBuilder::new(ModelSelection::new(self.provider_id.clone(), model))
                .with_harness_transform(move |builder| builder.try_provider_arc(move || factory()))
        }
    }

    pub struct ClientBuilder {
        provider_id: ProviderId,
        base_url: String,
        api_key: Option<String>,
        headers: BTreeMap<String, String>,
        transport: Option<Arc<dyn HttpTransport>>,
        transport_config: Option<ReqwestTransportConfig>,
    }

    impl ClientBuilder {
        pub fn provider_id(mut self, id: impl Into<ProviderId>) -> Self {
            self.provider_id = id.into();
            self
        }

        pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
            self.api_key = Some(api_key.into());
            self
        }

        pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
            self.headers.insert(name.into(), value.into());
            self
        }

        pub fn transport(mut self, transport: Arc<dyn HttpTransport>) -> Self {
            self.transport = Some(transport);
            self
        }

        pub fn transport_config(mut self, config: ReqwestTransportConfig) -> Self {
            self.transport_config = Some(config);
            self
        }

        pub fn build(self) -> Result<Client, PiError> {
            let transport = build_transport(self.transport, self.transport_config)?;
            let mut config = match self.api_key {
                Some(key) => OpenAiCompatibleConfig::new(self.base_url, key),
                None => OpenAiCompatibleConfig::without_api_key(self.base_url),
            }
            .provider_id(self.provider_id.clone());
            for (name, value) in self.headers {
                config = config.header(name, value);
            }
            // Validate eagerly at client construction time.
            let _ = OpenAiCompatiblePlugin::with_transport(config.clone(), Arc::clone(&transport))?;
            Ok(Client {
                provider_id: self.provider_id,
                factory: Arc::new(move || {
                    OpenAiCompatiblePlugin::with_transport(config.clone(), Arc::clone(&transport))
                        .map(|plugin| Arc::new(plugin) as Arc<dyn ProviderPlugin>)
                        .map_err(|error| error.to_string())
                }),
            })
        }
    }
}

#[cfg(feature = "google")]
pub mod google {
    use std::sync::Arc;

    use pi_core::{ModelId, ModelSelection};
    use pi_plugin::ProviderPlugin;
    use pi_plugin_google::GooglePlugin;
    use pi_provider::HttpTransport;

    use super::read_nonempty_env;
    use crate::agent::AgentBuilder;
    use crate::error::PiError;

    pub const GEMINI_2_5_PRO: &str = "gemini-2.5-pro";
    pub const GEMINI_2_5_FLASH: &str = "gemini-2.5-flash";

    /// Pure programmable Google Gemini client.
    #[derive(Clone)]
    pub struct Client {
        factory: Arc<dyn Fn() -> Result<Arc<dyn ProviderPlugin>, String> + Send + Sync>,
    }

    impl Client {
        pub fn new(api_key: impl Into<String>) -> Result<Self, PiError> {
            let key = api_key.into();
            let transport: Arc<dyn HttpTransport> = Arc::new(pi_provider::ReqwestTransport::new());
            let _ = GooglePlugin::new_with_transport(Some(key.clone()), Arc::clone(&transport))?;
            Ok(Self {
                factory: Arc::new(move || {
                    GooglePlugin::new_with_transport(Some(key.clone()), Arc::clone(&transport))
                        .map(|plugin| Arc::new(plugin) as Arc<dyn ProviderPlugin>)
                        .map_err(|error| error.to_string())
                }),
            })
        }

        pub fn from_env() -> Result<Self, PiError> {
            Self::new(read_nonempty_env("GEMINI_API_KEY")?)
        }

        pub fn agent(&self, model: impl Into<ModelId>) -> AgentBuilder {
            let factory = Arc::clone(&self.factory);
            AgentBuilder::new(ModelSelection::new("google", model))
                .with_harness_transform(move |builder| builder.try_provider_arc(move || factory()))
        }
    }
}

#[cfg(feature = "openrouter")]
pub mod openrouter {
    use std::sync::Arc;

    use pi_core::{ModelId, ModelSelection};
    use pi_plugin::ProviderPlugin;
    use pi_plugin_openrouter::OpenRouterPlugin;
    use pi_provider::HttpTransport;

    use super::read_nonempty_env;
    use crate::agent::AgentBuilder;
    use crate::error::PiError;

    /// Pure programmable OpenRouter client.
    #[derive(Clone)]
    pub struct Client {
        factory: Arc<dyn Fn() -> Result<Arc<dyn ProviderPlugin>, String> + Send + Sync>,
    }

    impl Client {
        pub fn new(api_key: impl Into<String>) -> Result<Self, PiError> {
            let key = api_key.into();
            let transport: Arc<dyn HttpTransport> = Arc::new(pi_provider::ReqwestTransport::new());
            let _ =
                OpenRouterPlugin::new_with_transport(Some(key.clone()), Arc::clone(&transport))?;
            Ok(Self {
                factory: Arc::new(move || {
                    OpenRouterPlugin::new_with_transport(Some(key.clone()), Arc::clone(&transport))
                        .map(|plugin| Arc::new(plugin) as Arc<dyn ProviderPlugin>)
                        .map_err(|error| error.to_string())
                }),
            })
        }

        pub fn from_env() -> Result<Self, PiError> {
            Self::new(read_nonempty_env("OPENROUTER_API_KEY")?)
        }

        pub fn agent(&self, model: impl Into<ModelId>) -> AgentBuilder {
            let factory = Arc::clone(&self.factory);
            AgentBuilder::new(ModelSelection::new("openrouter", model))
                .with_harness_transform(move |builder| builder.try_provider_arc(move || factory()))
        }
    }
}

#[cfg(feature = "catalog")]
mod catalog_router {
    use std::sync::Arc;

    use pi_core::ProviderId;
    use pi_provider::{
        CredentialRepository, CredentialStore, EnvLookup, ReqwestTransportConfig, StoredCredential,
        process_env_lookup,
    };
    use pi_provider_catalog::{BuiltinProviderSet, ProviderCatalogConfig};
    use pi_runtime::ResourceDiagnostic;
    use serde_json::Value;

    use crate::agent::{AgentBuilder, IntoModelSelection};
    use crate::error::PiError;

    /// Multi-provider programmable catalog supporting dynamic cross-vendor model switching,
    /// OAuth refresh via [`CredentialRepository`], and programmatic `models.json` routing.
    #[derive(Clone)]
    pub struct Catalog {
        config: ProviderCatalogConfig,
        diagnostics: Vec<ResourceDiagnostic>,
    }

    impl Catalog {
        pub fn builder() -> CatalogBuilder {
            CatalogBuilder {
                config: ProviderCatalogConfig::from_store(CredentialStore::new())
                    .with_offline(true),
            }
        }

        pub fn diagnostics(&self) -> &[ResourceDiagnostic] {
            &self.diagnostics
        }

        pub fn config(&self) -> &ProviderCatalogConfig {
            &self.config
        }

        pub fn agent(&self, selection: impl IntoModelSelection) -> Result<AgentBuilder, PiError> {
            let selection = selection.into_model_selection()?;
            let config = self.config.clone();
            let providers = BuiltinProviderSet::prepare(&config)?;
            Ok(
                AgentBuilder::new(selection).with_harness_transform(move |builder| {
                    providers.register_harness(builder, &config)
                }),
            )
        }
    }

    pub struct CatalogBuilder {
        config: ProviderCatalogConfig,
    }

    impl CatalogBuilder {
        pub fn api_key(mut self, provider: impl Into<String>, api_key: impl Into<String>) -> Self {
            self.config = self.config.with_api_key(provider, api_key);
            self
        }

        pub fn credential(
            mut self,
            provider: impl Into<String>,
            credential: StoredCredential,
        ) -> Self {
            self.config = self.config.with_credential(provider, credential);
            self
        }

        pub fn repository(mut self, repository: Arc<dyn CredentialRepository>) -> Self {
            self.config = ProviderCatalogConfig::new(repository).with_offline(self.config.offline);
            self
        }

        pub fn models_document(
            mut self,
            source_label: impl Into<String>,
            content: impl Into<String>,
        ) -> Self {
            self.config = self.config.with_models_document(source_label, content);
            self
        }

        pub fn provider_model_config(
            mut self,
            provider: impl Into<ProviderId>,
            config: Value,
        ) -> Self {
            self.config = self.config.with_provider_model_config(provider, config);
            self
        }

        pub fn env_lookup(mut self, env_lookup: EnvLookup) -> Self {
            self.config = self.config.with_env_lookup(env_lookup);
            self
        }

        pub fn with_process_env(mut self) -> Self {
            self.config = self
                .config
                .with_ambient_host_environment(process_env_lookup());
            self
        }

        pub fn transport_config(mut self, config: ReqwestTransportConfig) -> Self {
            self.config = self.config.with_transport_config(config);
            self
        }

        /// Enables live account-scoped catalog refreshes (e.g. OpenRouter/Radius) during `build()`.
        /// Disabled (`offline = true`) by default so building a router performs zero network I/O.
        pub fn live_catalog_refresh(mut self, enabled: bool) -> Self {
            self.config = self.config.with_offline(!enabled);
            self
        }

        pub async fn build(self) -> Result<Catalog, PiError> {
            let (_, diagnostics) = self.config.prepare().await?;
            Ok(Catalog {
                config: self.config,
                diagnostics,
            })
        }
    }
}

#[cfg(feature = "catalog")]
pub use catalog_router::{Catalog, CatalogBuilder};
#[cfg(feature = "catalog")]
pub use pi_provider_catalog as catalog;
