use std::collections::BTreeMap;
use std::sync::Arc;

use pi_core::{AnyModelSpec, ModelSpec, ProviderId};
use pi_plugin_openai::{CodexCredentials, CodexTransportOptions};
use pi_provider::{
    CredentialRepository, CredentialStore, EnvLookup, ReqwestTransportConfig, StoredCredential,
};
use pi_runtime::{ResourceDiagnostic, RuntimeError};
use serde_json::Value;

use super::BuiltinProviderSet;

pub const DEFAULT_PRIMARY_PROVIDER: &str = "openai-compatible";
pub const DEFAULT_PRIMARY_BASE_URL: &str = "https://api.openai.com/v1";

/// Pure programmable configuration for assembling the built-in LLM provider catalog and
/// `ModelsPlugin` routing layer. Contains only values and trait ports—no filesystem paths.
#[derive(Clone)]
pub struct ProviderCatalogConfig {
    pub credentials: Arc<dyn CredentialRepository>,
    inline_store: Option<CredentialStore>,
    pub models_document: Option<(String, String)>,
    pub models_read_error: Option<String>,
    pub primary_provider: String,
    pub primary_base_url: String,
    pub primary_api_key: Option<String>,
    pub provider_model_configs: BTreeMap<ProviderId, Value>,
    pub codex_credentials: CodexCredentials,
    pub radius_cached_models: BTreeMap<String, Vec<ModelSpec>>,
    pub radius_cached_all_models: BTreeMap<String, Vec<AnyModelSpec>>,
    pub env_lookup: Option<EnvLookup>,
    pub ambient_cloud_credentials: bool,
    pub transport_config: ReqwestTransportConfig,
    pub codex_transport_options: CodexTransportOptions,
    pub http_proxy: Option<String>,
    pub offline: bool,
}

impl std::fmt::Debug for ProviderCatalogConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderCatalogConfig")
            .field("primary_provider", &self.primary_provider)
            .field("primary_base_url", &self.primary_base_url)
            .field(
                "models_source",
                &self.models_document.as_ref().map(|(source, _)| source),
            )
            .field(
                "provider_model_configs",
                &self.provider_model_configs.keys().collect::<Vec<_>>(),
            )
            .field("has_env_lookup", &self.env_lookup.is_some())
            .field("ambient_cloud_credentials", &self.ambient_cloud_credentials)
            .field("offline", &self.offline)
            .finish()
    }
}

impl Default for ProviderCatalogConfig {
    fn default() -> Self {
        Self::from_store(CredentialStore::new())
    }
}

impl ProviderCatalogConfig {
    /// Constructs a pure programmable catalog configuration over a [`CredentialRepository`].
    /// Performs no disk reads and ignores ambient OS environment variables by default.
    pub fn new(credentials: Arc<dyn CredentialRepository>) -> Self {
        Self {
            credentials,
            inline_store: None,
            models_document: None,
            models_read_error: None,
            primary_provider: DEFAULT_PRIMARY_PROVIDER.to_owned(),
            primary_base_url: DEFAULT_PRIMARY_BASE_URL.to_owned(),
            primary_api_key: None,
            provider_model_configs: BTreeMap::new(),
            codex_credentials: CodexCredentials::default(),
            radius_cached_models: BTreeMap::new(),
            radius_cached_all_models: BTreeMap::new(),
            env_lookup: None,
            ambient_cloud_credentials: false,
            transport_config: ReqwestTransportConfig::default(),
            codex_transport_options: CodexTransportOptions::default(),
            http_proxy: None,
            offline: false,
        }
    }

    pub fn from_store(store: CredentialStore) -> Self {
        let mut config = Self::new(store.clone().into_repository());
        config.inline_store = Some(store);
        config
    }

    /// Inserts an API key into the configuration's in-process [`CredentialStore`].
    /// If constructed over an external [`CredentialRepository`], wraps existing entries into
    /// an in-process store first so caller-supplied repository state is not mutated.
    pub fn with_api_key(mut self, provider: impl Into<String>, api_key: impl Into<String>) -> Self {
        self = self.with_credential(provider, StoredCredential::api_key(api_key));
        self
    }

    pub fn with_credential(
        mut self,
        provider: impl Into<String>,
        credential: StoredCredential,
    ) -> Self {
        let store = match self.inline_store.take() {
            Some(store) => store,
            None => CredentialStore::from(self.credentials.read_all().unwrap_or_default()),
        };
        store.insert(provider, credential);
        self.credentials = store.clone().into_repository();
        self.inline_store = Some(store);
        self
    }

    /// Prepares a [`BuiltinProviderSet`] and its model catalog snapshot in one step.
    pub async fn prepare(
        &self,
    ) -> Result<(BuiltinProviderSet, Vec<ResourceDiagnostic>), RuntimeError> {
        BuiltinProviderSet::prepare_with_catalog(self, None).await
    }

    /// Injects raw `models.json` content already read by a caller or host.
    pub fn with_models_document(
        mut self,
        source_label: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        self.models_document = Some((source_label.into(), content.into()));
        self
    }

    pub fn with_models_read_error(mut self, error: impl Into<String>) -> Self {
        self.models_read_error = Some(error.into());
        self
    }

    pub fn with_primary_provider(mut self, provider: impl Into<String>) -> Self {
        self.primary_provider = provider.into();
        self
    }

    pub fn with_primary_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.primary_base_url = base_url.into();
        self
    }

    pub fn with_primary_api_key(mut self, api_key: Option<String>) -> Self {
        self.primary_api_key = api_key;
        self
    }

    /// Injects a programmatic `models.json`-compatible provider configuration.
    pub fn with_provider_model_config(
        mut self,
        provider: impl Into<ProviderId>,
        config: Value,
    ) -> Self {
        self.provider_model_configs.insert(provider.into(), config);
        self
    }

    pub fn with_codex_credentials(mut self, codex_credentials: CodexCredentials) -> Self {
        self.codex_credentials = codex_credentials;
        self
    }

    pub fn with_radius_cached_models(
        mut self,
        cached_models: BTreeMap<String, Vec<ModelSpec>>,
    ) -> Self {
        self.radius_cached_models = cached_models;
        self
    }

    pub fn with_radius_cached_all_models(
        mut self,
        cached_models: BTreeMap<String, Vec<AnyModelSpec>>,
    ) -> Self {
        self.radius_cached_models = cached_models
            .iter()
            .map(|(id, models)| {
                let chats = models
                    .iter()
                    .filter_map(|m| match m {
                        AnyModelSpec::Chat(chat) => Some(chat.clone()),
                        _ => None,
                    })
                    .collect();
                (id.clone(), chats)
            })
            .collect();
        self.radius_cached_all_models = cached_models;
        self
    }

    /// Explicitly opts into an environment lookup without enabling host cloud credential files.
    pub fn with_env_lookup(mut self, env_lookup: EnvLookup) -> Self {
        self.env_lookup = Some(env_lookup);
        self
    }

    /// Explicitly opts into both environment-variable resolution and ambient host cloud
    /// credential chains (such as AWS profile/CLI and GCP Application Default Credentials).
    pub fn with_ambient_host_environment(mut self, env_lookup: EnvLookup) -> Self {
        self.env_lookup = Some(env_lookup);
        self.ambient_cloud_credentials = true;
        self
    }

    pub fn with_transport_config(mut self, transport_config: ReqwestTransportConfig) -> Self {
        self.transport_config = transport_config;
        self
    }

    pub fn with_codex_transport_options(
        mut self,
        codex_transport_options: CodexTransportOptions,
    ) -> Self {
        self.codex_transport_options = codex_transport_options;
        self
    }

    pub fn with_http_proxy(mut self, http_proxy: Option<String>) -> Self {
        self.http_proxy = http_proxy;
        self
    }

    pub fn with_offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    pub(crate) fn lookup_env(&self, name: &str) -> Option<String> {
        self.env_lookup.as_ref().and_then(|lookup| lookup(name))
    }

    pub(crate) fn env_map(&self, keys: &[&str]) -> BTreeMap<String, String> {
        let Some(lookup) = &self.env_lookup else {
            return BTreeMap::new();
        };
        keys.iter()
            .filter_map(|key| lookup(key).map(|value| ((*key).to_owned(), value)))
            .collect()
    }

    pub(crate) fn is_effectively_offline(&self) -> bool {
        self.offline
            || self.lookup_env("PI_OFFLINE").is_some_and(|value| {
                let normalized = value.trim().to_ascii_lowercase();
                matches!(normalized.as_str(), "1" | "true" | "yes")
            })
    }

    pub(crate) fn selected_api_key(&self, provider: &str) -> Option<String> {
        (self.primary_provider == provider)
            .then(|| self.primary_api_key.clone())
            .flatten()
    }
}
