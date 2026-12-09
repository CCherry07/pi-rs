use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use pi_plugin::ProviderPlugin;
use pi_plugin_anthropic::AnthropicPlugin;
use pi_plugin_azure_openai::AzureOpenAiPlugin;
use pi_plugin_bedrock::AmazonBedrockPlugin;
use pi_plugin_copilot::{GitHubCopilotPlugin, GitHubCopilotStoredMetadata};
use pi_plugin_google::{GooglePlugin, GoogleVertexPlugin};
use pi_plugin_mistral::MistralPlugin;
use pi_plugin_openai::{
    CodexCredentials, CodexTransportOptions, OpenAiCodexPlugin, OpenAiCompatibleConfig,
    OpenAiCompatiblePlugin,
};
use pi_plugin_openrouter::OpenRouterPlugin;
use pi_plugin_xai::XAiPlugin;
use pi_provider::{
    AuthCredentialSource, CredentialPrecedence, HttpTransport, ReqwestTransport, StoredCredential,
    raw_metadata,
};
use pi_runtime::{DiagnosticKind, PiRuntimeBuilder, ResourceDiagnostic, RuntimeError};

use super::DynamicProviderCandidate;
use super::config::ProviderCatalogConfig;
use super::oauth::{
    BuiltinOAuthRefresher, builtin_credential_source, builtin_credential_source_with_precedence,
};
use super::refresh::legacy_radius_gateway_config;

pub struct BuiltinProviderSet {
    pub(super) transport: Arc<dyn HttpTransport>,
    codex_transport_options: CodexTransportOptions,
    pub(super) stored_credentials: BTreeMap<String, StoredCredential>,
    pub(super) openrouter_catalog: Vec<pi_core::ModelSpec>,
    pub(super) radius_catalogs: BTreeMap<String, (String, String, Vec<pi_core::ModelSpec>)>,
    pub(super) radius_dynamic_all: BTreeMap<String, Option<Vec<pi_core::AnyModelSpec>>>,
    pub(super) refreshed_radius: BTreeMap<String, Vec<pi_core::ModelSpec>>,
    pub(super) refreshed_radius_all: BTreeMap<String, Vec<pi_core::AnyModelSpec>>,
    pub(super) models_snapshot: Option<pi_plugin_models::ModelsPlugin>,
    provider_config: OpenAiCompatibleConfig,
    stored_copilot: Option<(String, GitHubCopilotStoredMetadata)>,
    codex_credentials: CodexCredentials,
}

pub trait ProviderPluginSink: Sized {
    fn register_provider<F, P>(self, factory: F) -> Self
    where
        F: Fn() -> P + Send + Sync + 'static,
        P: ProviderPlugin + 'static;

    fn try_register_provider<F, P, E>(self, factory: F) -> Self
    where
        F: Fn() -> Result<P, E> + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
        E: std::fmt::Display;
}

impl ProviderPluginSink for PiRuntimeBuilder {
    fn register_provider<F, P>(self, factory: F) -> Self
    where
        F: Fn() -> P + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
    {
        self.provider_factory(factory)
    }

    fn try_register_provider<F, P, E>(self, factory: F) -> Self
    where
        F: Fn() -> Result<P, E> + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
        E: std::fmt::Display,
    {
        self.try_provider(factory)
    }
}

impl BuiltinProviderSet {
    pub fn prepare(config: &ProviderCatalogConfig) -> Result<Self, RuntimeError> {
        Self::load(config, None, configured_transport(config)?)
    }

    pub async fn prepare_with_catalog(
        config: &ProviderCatalogConfig,
        dynamic: Option<&DynamicProviderCandidate>,
    ) -> Result<(Self, Vec<ResourceDiagnostic>), RuntimeError> {
        if let Some(error) = &config.models_read_error {
            return Err(RuntimeError::Build(error.clone()));
        }
        let mut providers = Self::prepare(config)?;
        let mut options = providers.model_options(config);
        if let Some(dynamic) = dynamic {
            for (id, value) in dynamic.provider_configs() {
                options = options.extension_provider_config(id, value);
            }
        }
        providers.models_snapshot = Some(
            pi_plugin_models::ModelsPlugin::load_with_transport(
                options,
                providers.transport.clone(),
            )
            .map_err(|error| RuntimeError::Build(error.to_string()))?,
        );
        let make_diagnostic = |message: String| match config.models_document.as_ref() {
            Some((label, _)) => {
                ResourceDiagnostic::for_source(DiagnosticKind::Warning, label.clone(), message)
            }
            None => ResourceDiagnostic::for_source(DiagnosticKind::Warning, "models", message),
        };
        let mut diagnostics = Vec::new();
        if let Err(message) = providers.refresh_openrouter(config).await {
            diagnostics.push(make_diagnostic(message));
        }
        for message in providers.refresh_radius_catalogs(config).await {
            diagnostics.push(make_diagnostic(message));
        }
        if !providers.refreshed_radius_all.is_empty() {
            let mut refreshed_options = providers.model_options(config);
            if let Some(dynamic) = dynamic {
                for (id, value) in dynamic.provider_configs() {
                    refreshed_options = refreshed_options.extension_provider_config(id, value);
                }
            }
            providers.models_snapshot = Some(
                pi_plugin_models::ModelsPlugin::load_with_transport(
                    refreshed_options,
                    providers.transport.clone(),
                )
                .map_err(|error| RuntimeError::Build(error.to_string()))?,
            );
        }
        Ok((providers, diagnostics))
    }

    pub fn prepare_with_overrides(
        config: &ProviderCatalogConfig,
        codex_override: Option<CodexCredentials>,
        transport: Option<Arc<dyn HttpTransport>>,
    ) -> Result<Self, RuntimeError> {
        let transport = match transport {
            Some(transport) => transport,
            None => configured_transport(config)?,
        };
        Self::load(config, codex_override, transport)
    }

    fn load(
        config: &ProviderCatalogConfig,
        codex_override: Option<CodexCredentials>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, RuntimeError> {
        let codex_transport_options = config.codex_transport_options.clone();
        let stored_credentials = config.credentials.read_all().map_err(RuntimeError::Build)?;
        let stored_copilot = stored_credentials
            .get("github-copilot")
            .and_then(|credential| {
                let token = credential.secret()?.to_owned();
                let (StoredCredential::ApiKey { extra, .. }
                | StoredCredential::Oauth { extra, .. }) = credential;
                Some((
                    token,
                    GitHubCopilotStoredMetadata::from_extensions(
                        credential.is_oauth(),
                        &raw_metadata(extra),
                    ),
                ))
            });
        let effective_api_key = config
            .primary_api_key
            .clone()
            .or_else(|| stored_secret(&stored_credentials, &config.primary_provider));
        let provider_config = effective_api_key
            .as_ref()
            .map_or_else(
                || OpenAiCompatibleConfig::without_api_key(&config.primary_base_url),
                |api_key| OpenAiCompatibleConfig::new(&config.primary_base_url, api_key),
            )
            .provider_id(config.primary_provider.clone());
        let codex_credentials = codex_override.unwrap_or_else(|| {
            stored_credentials
                .get("openai-codex")
                .and_then(StoredCredential::secret)
                .map(CodexCredentials::from_access_token)
                .unwrap_or_else(|| config.codex_credentials.clone())
        });
        let (radius_catalogs, radius_dynamic_all) =
            initial_radius_catalogs(config, &stored_credentials);

        Ok(Self {
            transport,
            codex_transport_options,
            openrouter_catalog: pi_plugin_openrouter::openrouter_models(),
            radius_catalogs,
            radius_dynamic_all,
            refreshed_radius: BTreeMap::new(),
            refreshed_radius_all: BTreeMap::new(),
            models_snapshot: None,
            stored_credentials,
            provider_config,
            stored_copilot,
            codex_credentials,
        })
    }

    pub(crate) fn radius_gateway_map(&self) -> BTreeMap<String, String> {
        self.radius_catalogs
            .iter()
            .map(|(id, (_, gateway, _))| (id.clone(), gateway.clone()))
            .collect()
    }

    /// Returns Radius catalogs refreshed over HTTP during [`Self::prepare_with_catalog`].
    /// Disk-backed hosts can persist these into `models-store.json`.
    pub fn refreshed_radius_models(&self) -> &BTreeMap<String, Vec<pi_core::ModelSpec>> {
        &self.refreshed_radius
    }

    /// Returns complete typed Radius catalogs (chat, classifier, and image) refreshed over HTTP.
    pub fn refreshed_radius_all_models(&self) -> &BTreeMap<String, Vec<pi_core::AnyModelSpec>> {
        &self.refreshed_radius_all
    }

    /// Builds `ModelsPluginOptions` from caller-supplied documents and programmatic configs.
    pub fn model_options(
        &self,
        config: &ProviderCatalogConfig,
    ) -> pi_plugin_models::ModelsPluginOptions {
        use pi_provider::CredentialKind;

        let credentials = config.credentials.clone();
        let radius_gateways = self.radius_gateway_map();
        let env_lookup = config.env_lookup.clone();
        let mut base_options = pi_plugin_models::ModelsPluginOptions::programmatic();
        if let Some((label, content)) = &config.models_document {
            base_options = base_options.with_models_document(label, content);
        }
        let factory_gateways = radius_gateways.clone();
        let factory_env = env_lookup.clone();
        let mut options = base_options
            .with_builtin_specialized_models()
            .credential_source_factory(move |id| {
                builtin_credential_source(
                    credentials.clone(),
                    &factory_gateways,
                    factory_env.clone(),
                    id.as_str(),
                    None,
                )
            });
        for (id, (name, gateway, _)) in &self.radius_catalogs {
            let dynamic = self.radius_dynamic_all.get(id).and_then(Option::as_ref);
            let is_default_gateway =
                pi_plugin_gateways::radius::normalize_radius_gateway_url(gateway)
                    == pi_plugin_gateways::radius::DEFAULT_RADIUS_GATEWAY;
            match dynamic {
                Some(all) => {
                    let specialized = all
                        .iter()
                        .filter(|m| m.model_type() != pi_core::ModelType::Chat)
                        .filter_map(|m| {
                            let mut val = serde_json::to_value(m).ok()?;
                            if let Some(obj) = val.as_object_mut() {
                                obj.remove("provider");
                            }
                            Some(val)
                        })
                        .collect::<Vec<_>>();
                    if specialized.is_empty() {
                        options = options.without_base_provider_config(id.as_str());
                    } else {
                        options = options.base_provider_config(
                            id.as_str(),
                            serde_json::json!({ "name": name, "models": specialized }),
                        );
                    }
                }
                None if !is_default_gateway => {
                    options = options.without_base_provider_config(id.as_str());
                }
                None => {}
            }
        }
        for (id, value) in &config.provider_model_configs {
            options = options.extension_provider_config(id.clone(), value.clone());
        }
        let default_radius_gateway = config
            .lookup_env(pi_plugin_gateways::radius::ENV_RADIUS_GATEWAY)
            .map(|url| pi_plugin_gateways::radius::normalize_radius_gateway_url(&url));
        let refresher = Arc::new(BuiltinOAuthRefresher::new(
            radius_gateways,
            default_radius_gateway,
        ));
        let mut environments: BTreeMap<String, Vec<String>> = BTreeMap::from([
            ("openai".to_owned(), vec!["OPENAI_API_KEY".to_owned()]),
            (
                "openrouter".to_owned(),
                vec!["OPENROUTER_API_KEY".to_owned()],
            ),
            (
                "github-copilot".to_owned(),
                vec!["COPILOT_GITHUB_TOKEN".to_owned()],
            ),
            ("typesafe".to_owned(), vec!["TYPESAFE_API_KEY".to_owned()]),
            ("radius".to_owned(), vec!["RADIUS_API_KEY".to_owned()]),
            (
                "cloudflare-workers-ai".to_owned(),
                vec![
                    "CLOUDFLARE_API_KEY".to_owned(),
                    "CLOUDFLARE_API_TOKEN".to_owned(),
                ],
            ),
        ]);
        for gateway_def in pi_plugin_gateways::gateway_definitions() {
            environments
                .entry(gateway_def.id.clone())
                .or_insert_with(|| gateway_def.environment.clone());
        }
        for id in self.radius_catalogs.keys() {
            environments
                .entry(id.clone())
                .or_insert_with(|| vec!["RADIUS_API_KEY".to_owned()]);
        }
        for id in self.stored_credentials.keys() {
            environments.entry(id.clone()).or_default();
        }
        environments
            .entry(config.primary_provider.clone())
            .or_default();
        for (id, variables) in environments {
            let explicit = config.selected_api_key(&id);
            let available = explicit.as_ref().is_some_and(|key| !key.trim().is_empty())
                || variables.iter().any(|key| config.lookup_env(key).is_some())
                || self.stored_credentials.get(&id).is_some_and(|credential| {
                    (!credential.is_oauth() || id != "openai") && credential.secret().is_some()
                });
            let environment = variables
                .into_iter()
                .map(|key| (key, CredentialKind::ApiKey))
                .collect();
            options = options.credential_source(
                id.clone(),
                Arc::new(
                    AuthCredentialSource::new(config.credentials.clone(), &id)
                        .with_explicit_key(explicit)
                        .with_environment(environment, env_lookup.clone())
                        .with_refresher(refresher.clone()),
                ),
                available,
            );
        }
        if let Some(key) = &config.primary_api_key {
            options = options.runtime_api_key(config.primary_provider.clone(), key.clone());
        }
        options
    }

    pub fn models_snapshot(&self) -> Option<pi_plugin_models::ModelsPlugin> {
        self.models_snapshot.clone()
    }

    pub fn transport(&self) -> Arc<dyn HttpTransport> {
        Arc::clone(&self.transport)
    }

    pub fn register_runtime(
        self,
        builder: PiRuntimeBuilder,
        config: &ProviderCatalogConfig,
    ) -> PiRuntimeBuilder {
        self.register_into(builder, config)
    }

    /// Registers all built-in provider plugins (without `ModelsPlugin`) onto any [`ProviderPluginSink`].
    pub fn register_providers<S: ProviderPluginSink>(
        self,
        sink: S,
        config: &ProviderCatalogConfig,
    ) -> S {
        self.register_into(sink, config)
    }

    /// Registers all built-in providers plus the prepared or configured `ModelsPlugin`
    /// onto a domain-neutral harness or runtime builder implementing [`ProviderPluginSink`].
    pub fn register_harness<S: ProviderPluginSink>(
        mut self,
        builder: S,
        config: &ProviderCatalogConfig,
    ) -> S {
        let snapshot = self.models_snapshot.take();
        let model_options = snapshot.is_none().then(|| self.model_options(config));
        let transport = self.transport();
        let builder = self.register_into(builder, config);
        if let Some(models) = snapshot {
            builder.register_provider(move || models.clone())
        } else if let Some(options) = model_options {
            builder.try_register_provider(move || {
                pi_plugin_models::ModelsPlugin::load_with_transport(
                    options.clone(),
                    Arc::clone(&transport),
                )
            })
        } else {
            builder
        }
    }

    fn register_into<S: ProviderPluginSink>(self, sink: S, config: &ProviderCatalogConfig) -> S {
        let radius_gateways = self.radius_gateway_map();
        let Self {
            transport,
            codex_transport_options,
            provider_config,
            stored_copilot,
            codex_credentials,
            stored_credentials,
            openrouter_catalog,
            radius_catalogs,
            ..
        } = self;
        let codex_source = builtin_source(config, &radius_gateways, "openai-codex");
        let xai_source = builtin_source(config, &radius_gateways, "xai");

        let sink = register_selected_primary(
            sink,
            config,
            &transport,
            &codex_transport_options,
            &codex_credentials,
            &codex_source,
            &stored_credentials,
            &xai_source,
            &provider_config,
            &radius_catalogs,
        );
        let sink = register_vendor_providers(
            sink,
            config,
            &radius_gateways,
            &transport,
            codex_transport_options,
            codex_credentials,
            codex_source,
            xai_source,
            &stored_credentials,
            stored_copilot,
            openrouter_catalog,
        );
        register_gateway_and_cloud_providers(
            sink,
            config,
            &radius_gateways,
            transport,
            &stored_credentials,
            radius_catalogs,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn register_selected_primary<S: ProviderPluginSink>(
    sink: S,
    config: &ProviderCatalogConfig,
    transport: &Arc<dyn HttpTransport>,
    codex_transport_options: &CodexTransportOptions,
    codex_credentials: &CodexCredentials,
    codex_source: &Arc<dyn pi_provider::CredentialSource>,
    stored_credentials: &BTreeMap<String, StoredCredential>,
    xai_source: &Arc<dyn pi_provider::CredentialSource>,
    provider_config: &OpenAiCompatibleConfig,
    radius_catalogs: &BTreeMap<String, (String, String, Vec<pi_core::ModelSpec>)>,
) -> S {
    if config.primary_provider == "openai-codex" {
        let credentials = codex_credentials.clone();
        let codex_source = Arc::clone(codex_source);
        let transport = Arc::clone(transport);
        let transport_options = codex_transport_options.clone();
        sink.register_provider(move || {
            OpenAiCodexPlugin::with_transport_options(
                credentials.clone(),
                Arc::clone(&transport),
                transport_options.clone(),
            )
            .with_credential_source(
                Arc::clone(&codex_source),
                Arc::clone(&transport),
                transport_options.clone(),
            )
        })
    } else if config.primary_provider == "xai" {
        let initial_xai = config
            .primary_api_key
            .clone()
            .or_else(|| config.lookup_env("XAI_API_KEY"))
            .or_else(|| stored_secret(stored_credentials, "xai"));
        let xai_source = Arc::clone(xai_source);
        let transport = Arc::clone(transport);
        sink.register_provider(move || {
            XAiPlugin::new_with_transport(initial_xai.clone(), Arc::clone(&transport))
                .with_credential_source(Arc::clone(&xai_source), Arc::clone(&transport))
        })
    } else if is_dedicated_builtin_provider(&config.primary_provider, radius_catalogs) {
        sink
    } else {
        let provider_config = provider_config.clone();
        let transport = Arc::clone(transport);
        sink.try_register_provider(move || {
            OpenAiCompatiblePlugin::with_transport(provider_config.clone(), Arc::clone(&transport))
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn register_vendor_providers<S: ProviderPluginSink>(
    sink: S,
    config: &ProviderCatalogConfig,
    radius_gateways: &BTreeMap<String, String>,
    transport: &Arc<dyn HttpTransport>,
    codex_transport_options: CodexTransportOptions,
    codex_credentials: CodexCredentials,
    codex_source: Arc<dyn pi_provider::CredentialSource>,
    xai_source: Arc<dyn pi_provider::CredentialSource>,
    stored_credentials: &BTreeMap<String, StoredCredential>,
    stored_copilot: Option<(String, GitHubCopilotStoredMetadata)>,
    openrouter_catalog: Vec<pi_core::ModelSpec>,
) -> S {
    let openai_key = config
        .selected_api_key("openai")
        .or_else(|| config.lookup_env("OPENAI_API_KEY"))
        .or_else(|| stored_secret(stored_credentials, "openai"));
    let openai_source = builtin_source(config, radius_gateways, "openai");
    let sink = sink.try_register_provider({
        let transport = Arc::clone(transport);
        move || {
            pi_plugin_openai::OpenAiPlugin::from_stored_with_transport(
                openai_key.clone(),
                Arc::clone(&openai_source),
                Arc::clone(&transport),
            )
        }
    });

    let anthropic_explicit = config.selected_api_key("anthropic");
    let anthropic_env_auth = config.lookup_env("ANTHROPIC_AUTH_TOKEN");
    let anthropic_env_oauth = config.lookup_env("ANTHROPIC_OAUTH_TOKEN");
    let anthropic_env_key = config.lookup_env("ANTHROPIC_API_KEY");
    let stored_anthropic = stored_credentials.get("anthropic").cloned();
    let anthropic_source = builtin_source(config, radius_gateways, "anthropic");
    let sink = sink.register_provider({
        let transport = Arc::clone(transport);
        move || {
            let plugin = if let Some(api_key) = &anthropic_explicit {
                AnthropicPlugin::with_api_key_and_transport(api_key.clone(), Arc::clone(&transport))
            } else if let Some(token) = &anthropic_env_auth {
                AnthropicPlugin::new_isolated_with_transport(
                    Some((token.as_str(), false)),
                    Arc::clone(&transport),
                )
            } else if let Some(token) = &anthropic_env_oauth {
                AnthropicPlugin::new_isolated_with_transport(
                    Some((token.as_str(), true)),
                    Arc::clone(&transport),
                )
            } else if let Some(key) = &anthropic_env_key {
                AnthropicPlugin::new_isolated_with_transport(
                    Some((key.as_str(), false)),
                    Arc::clone(&transport),
                )
            } else {
                AnthropicPlugin::new_isolated_with_transport(
                    stored_anthropic.as_ref().and_then(|credential| {
                        credential
                            .secret()
                            .map(|secret| (secret, credential.is_oauth()))
                    }),
                    Arc::clone(&transport),
                )
            };
            plugin.with_credential_source(Arc::clone(&anthropic_source), Arc::clone(&transport))
        }
    });

    let sink = if config.primary_provider == "openai-codex" {
        sink
    } else {
        let transport = Arc::clone(transport);
        sink.register_provider(move || {
            OpenAiCodexPlugin::with_transport_options(
                codex_credentials.clone(),
                Arc::clone(&transport),
                codex_transport_options.clone(),
            )
            .with_credential_source(
                Arc::clone(&codex_source),
                Arc::clone(&transport),
                codex_transport_options.clone(),
            )
        })
    };

    let sink = if config.primary_provider == "xai" {
        sink
    } else {
        let initial_xai = config
            .lookup_env("XAI_API_KEY")
            .or_else(|| stored_secret(stored_credentials, "xai"));
        let transport = Arc::clone(transport);
        sink.register_provider(move || {
            XAiPlugin::new_with_transport(initial_xai.clone(), Arc::clone(&transport))
                .with_credential_source(Arc::clone(&xai_source), Arc::clone(&transport))
        })
    };

    let google_initial = config
        .selected_api_key("google")
        .or_else(|| config.lookup_env("GEMINI_API_KEY"))
        .or_else(|| stored_secret(stored_credentials, "google"));
    let google_source = builtin_source(config, radius_gateways, "google");
    let sink = sink.try_register_provider({
        let transport = Arc::clone(transport);
        move || {
            GooglePlugin::new_with_transport(google_initial.clone(), Arc::clone(&transport)).map(
                |plugin| {
                    plugin
                        .with_credential_source(Arc::clone(&google_source), Arc::clone(&transport))
                },
            )
        }
    });

    let vertex_explicit = config.selected_api_key("google-vertex");
    let stored_vertex = stored_credentials.get("google-vertex").cloned();
    let vertex_ambient = config.ambient_cloud_credentials;
    let vertex_env_values = config.env_map(&[
        "GOOGLE_CLOUD_API_KEY",
        "GOOGLE_CLOUD_ACCESS_TOKEN",
        "GOOGLE_OAUTH_ACCESS_TOKEN",
        "GOOGLE_CLOUD_PROJECT",
        "GCLOUD_PROJECT",
        "GOOGLE_CLOUD_LOCATION",
        "GOOGLE_APPLICATION_CREDENTIALS",
    ]);
    let vertex_source = builtin_credential_source_with_precedence(
        config.credentials.clone(),
        radius_gateways,
        config.env_lookup.clone(),
        "google-vertex",
        config.selected_api_key("google-vertex"),
        CredentialPrecedence::StoredFirst,
    );
    let sink = sink.try_register_provider({
        let transport = Arc::clone(transport);
        move || {
            let mut merged_env = vertex_env_values.clone();
            if let Some(stored_env) = stored_vertex
                .as_ref()
                .and_then(StoredCredential::environment)
            {
                merged_env.extend(stored_env.clone());
            }
            let key = vertex_explicit.clone().or_else(|| {
                stored_vertex
                    .as_ref()
                    .and_then(StoredCredential::secret)
                    .map(str::to_owned)
            });
            let base = if vertex_ambient {
                match &vertex_explicit {
                    Some(api_key) => GoogleVertexPlugin::new_with_transport(
                        Some(api_key.clone()),
                        Arc::clone(&transport),
                    ),
                    None => GoogleVertexPlugin::from_stored_with_environment_and_transport(
                        key,
                        merged_env,
                        Arc::clone(&transport),
                    ),
                }
            } else {
                GoogleVertexPlugin::new_isolated_with_transport(
                    key,
                    merged_env,
                    Arc::clone(&transport),
                )
            };
            base.map(|plugin| {
                if vertex_ambient {
                    plugin.with_ambient_credential_source(
                        Arc::clone(&vertex_source),
                        Arc::clone(&transport),
                    )
                } else {
                    plugin
                        .with_credential_source(Arc::clone(&vertex_source), Arc::clone(&transport))
                }
            })
        }
    });

    let mistral_initial = config
        .selected_api_key("mistral")
        .or_else(|| config.lookup_env("MISTRAL_API_KEY"))
        .or_else(|| stored_secret(stored_credentials, "mistral"));
    let mistral_source = builtin_source(config, radius_gateways, "mistral");
    let sink = sink.try_register_provider({
        let transport = Arc::clone(transport);
        move || {
            MistralPlugin::new_with_transport(mistral_initial.clone(), Arc::clone(&transport)).map(
                |plugin| {
                    plugin
                        .with_credential_source(Arc::clone(&mistral_source), Arc::clone(&transport))
                },
            )
        }
    });

    let azure_explicit = config
        .selected_api_key("azure")
        .or_else(|| config.selected_api_key("azure-openai-responses"));
    let azure_initial = azure_explicit
        .clone()
        .or_else(|| config.lookup_env("AZURE_OPENAI_API_KEY"))
        .or_else(|| stored_secret(stored_credentials, "azure"))
        .or_else(|| stored_secret(stored_credentials, "azure-openai-responses"));
    let azure_env_values = config.env_map(&[
        "AZURE_OPENAI_BASE_URL",
        "AZURE_OPENAI_RESOURCE_NAME",
        "AZURE_OPENAI_API_VERSION",
        "AZURE_OPENAI_DEPLOYMENT_NAME_MAP",
    ]);
    let azure_source = builtin_credential_source(
        config.credentials.clone(),
        radius_gateways,
        config.env_lookup.clone(),
        "azure",
        azure_explicit,
    );
    let azure_compatibility_source = builtin_credential_source(
        config.credentials.clone(),
        radius_gateways,
        config.env_lookup.clone(),
        "azure-openai-responses",
        config
            .selected_api_key("azure-openai-responses")
            .or_else(|| config.selected_api_key("azure")),
    );
    let sink = sink.try_register_provider({
        let transport = Arc::clone(transport);
        move || {
            AzureOpenAiPlugin::new_isolated_with_transport(
                azure_initial.clone(),
                &azure_env_values,
                Arc::clone(&transport),
            )
            .map(|plugin| {
                plugin.with_credential_sources(
                    Arc::clone(&azure_source),
                    Arc::clone(&azure_compatibility_source),
                    Arc::clone(&transport),
                )
            })
        }
    });

    let openrouter_initial = config
        .selected_api_key("openrouter")
        .or_else(|| config.lookup_env("OPENROUTER_API_KEY"))
        .or_else(|| stored_secret(stored_credentials, "openrouter"));
    let openrouter_source = builtin_source(config, radius_gateways, "openrouter");
    let sink = sink.try_register_provider({
        let transport = Arc::clone(transport);
        move || {
            OpenRouterPlugin::new_with_transport(openrouter_initial.clone(), Arc::clone(&transport))
                .map(|plugin| {
                    plugin
                        .with_catalog(openrouter_catalog.clone())
                        .with_credential_source(
                            Arc::clone(&openrouter_source),
                            Arc::clone(&transport),
                        )
                })
        }
    });

    let copilot_explicit = config.selected_api_key("github-copilot");
    let copilot_env_token = config.lookup_env("COPILOT_GITHUB_TOKEN");
    let copilot_env_domain = config.lookup_env("GITHUB_COPILOT_ENTERPRISE_DOMAIN");
    let copilot_source = builtin_source(config, radius_gateways, "github-copilot");
    sink.try_register_provider({
        let transport = Arc::clone(transport);
        move || {
            let base = if let Some(token) = &copilot_explicit {
                GitHubCopilotPlugin::new_with_transport(
                    Some(token.clone()),
                    None,
                    Arc::clone(&transport),
                )
            } else {
                let stored_token = stored_copilot.as_ref().map(|(token, _)| token.clone());
                let stored_domain = stored_copilot.as_ref().and_then(|(_, metadata)| {
                    metadata.credential("").enterprise_domain.map(str::to_owned)
                });
                let stored_models = stored_copilot.as_ref().and_then(|(_, metadata)| {
                    metadata
                        .credential("")
                        .available_model_ids
                        .map(|models| models.iter().cloned().collect::<BTreeSet<_>>())
                });
                let token = copilot_env_token.clone().or(stored_token);
                let domain = copilot_env_domain.clone().or(stored_domain);
                let available_models = copilot_env_token
                    .is_none()
                    .then_some(stored_models)
                    .flatten();
                GitHubCopilotPlugin::new_with_catalog_and_transport(
                    token,
                    domain,
                    available_models,
                    Arc::clone(&transport),
                )
            };
            base.map(|plugin| {
                plugin.with_credential_source(Arc::clone(&copilot_source), Arc::clone(&transport))
            })
        }
    })
}

fn register_gateway_and_cloud_providers<S: ProviderPluginSink>(
    mut sink: S,
    config: &ProviderCatalogConfig,
    radius_gateways: &BTreeMap<String, String>,
    transport: Arc<dyn HttpTransport>,
    stored_credentials: &BTreeMap<String, StoredCredential>,
    radius_catalogs: BTreeMap<String, (String, String, Vec<pi_core::ModelSpec>)>,
) -> S {
    let default_radius_gateway = config
        .lookup_env(pi_plugin_gateways::radius::ENV_RADIUS_GATEWAY)
        .map(|url| pi_plugin_gateways::radius::normalize_radius_gateway_url(&url));
    let refresher = Arc::new(BuiltinOAuthRefresher::new(
        radius_gateways.clone(),
        default_radius_gateway,
    ));
    for definition in pi_plugin_gateways::gateway_definitions() {
        let stored = stored_credentials.get(&definition.id);
        let explicit = config.selected_api_key(&definition.id);
        let mut available = explicit.is_some()
            || stored.and_then(StoredCredential::secret).is_some()
            || definition
                .environment
                .iter()
                .any(|key| config.lookup_env(key).is_some());
        if definition.id.starts_with("cloudflare-") {
            for key in ["CLOUDFLARE_ACCOUNT_ID", "CLOUDFLARE_GATEWAY_ID"] {
                if key == "CLOUDFLARE_GATEWAY_ID" && definition.id != "cloudflare-ai-gateway" {
                    continue;
                }
                available &= stored
                    .and_then(StoredCredential::environment)
                    .and_then(|env| env.get(key))
                    .is_some()
                    || config.lookup_env(key).is_some();
            }
        }
        let source: Arc<dyn pi_provider::CredentialSource> = Arc::new(
            AuthCredentialSource::new(config.credentials.clone(), &definition.id)
                .with_explicit_key(explicit)
                .with_environment(
                    definition
                        .environment
                        .iter()
                        .map(|key| (key.clone(), pi_provider::CredentialKind::ApiKey))
                        .collect(),
                    config.env_lookup.clone(),
                )
                .with_refresher(refresher.clone()),
        );
        let transport = Arc::clone(&transport);
        sink = sink.register_provider(move || {
            pi_plugin_gateways::GatewayPlugin::new(
                definition,
                Arc::clone(&source),
                available,
                Arc::clone(&transport),
            )
        });
    }

    for (id, (name, gateway, models)) in radius_catalogs {
        let initial_key = config
            .selected_api_key(&id)
            .or_else(|| config.lookup_env("RADIUS_API_KEY"))
            .or_else(|| stored_secret(stored_credentials, &id));
        let source: Arc<dyn pi_provider::CredentialSource> = Arc::new(
            AuthCredentialSource::new(config.credentials.clone(), &id)
                .with_explicit_key(config.selected_api_key(&id))
                .with_environment(
                    vec![("RADIUS_API_KEY".into(), pi_provider::CredentialKind::ApiKey)],
                    config.env_lookup.clone(),
                )
                .with_refresher(refresher.clone()),
        );
        let transport = Arc::clone(&transport);
        sink = sink.try_register_provider(move || {
            pi_plugin_gateways::radius::RadiusPlugin::new_with_transport(
                id.clone(),
                name.clone(),
                &gateway,
                initial_key.clone(),
                models.clone(),
                Arc::clone(&transport),
            )
            .map(|plugin| {
                plugin.with_credential_source(
                    name.clone(),
                    gateway.clone(),
                    Arc::clone(&source),
                    Arc::clone(&transport),
                )
            })
        });
    }

    let bedrock_explicit = config.selected_api_key("amazon-bedrock");
    let stored_bedrock = stored_credentials.get("amazon-bedrock").cloned();
    let bedrock_ambient = config.ambient_cloud_credentials;
    let bedrock_env_values = config.env_map(&[
        "AWS_REGION",
        "AWS_DEFAULT_REGION",
        "AWS_BEDROCK_BASE_URL",
        "AWS_BEARER_TOKEN_BEDROCK",
        "AWS_BEDROCK_SKIP_AUTH",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_PROFILE",
    ]);
    let bedrock_source = builtin_credential_source_with_precedence(
        config.credentials.clone(),
        radius_gateways,
        config.env_lookup.clone(),
        "amazon-bedrock",
        config.selected_api_key("amazon-bedrock"),
        CredentialPrecedence::StoredFirst,
    );
    sink.try_register_provider(move || {
        let token = bedrock_explicit.clone().or_else(|| {
            stored_bedrock
                .as_ref()
                .and_then(StoredCredential::secret)
                .map(str::to_owned)
        });
        let mut environment = bedrock_env_values.clone();
        if let Some(stored_env) = stored_bedrock
            .as_ref()
            .and_then(StoredCredential::environment)
        {
            environment.extend(stored_env.clone());
        }
        let base = if bedrock_ambient {
            AmazonBedrockPlugin::from_stored_with_transport(
                token,
                environment,
                Arc::clone(&transport),
            )
        } else {
            AmazonBedrockPlugin::new_isolated_with_transport(
                token,
                environment,
                Arc::clone(&transport),
            )
        };
        base.map(|plugin| {
            if bedrock_ambient {
                plugin.with_ambient_credential_source(
                    Arc::clone(&bedrock_source),
                    Arc::clone(&transport),
                )
            } else {
                plugin.with_credential_source(Arc::clone(&bedrock_source), Arc::clone(&transport))
            }
        })
    })
}

type InitialRadiusCatalogs = (
    BTreeMap<String, (String, String, Vec<pi_core::ModelSpec>)>,
    BTreeMap<String, Option<Vec<pi_core::AnyModelSpec>>>,
);

fn initial_radius_catalogs(
    config: &ProviderCatalogConfig,
    stored_credentials: &BTreeMap<String, StoredCredential>,
) -> InitialRadiusCatalogs {
    let mut catalogs = BTreeMap::new();
    let mut dynamic_all = BTreeMap::new();
    let default_gateway = config
        .lookup_env(pi_plugin_gateways::radius::ENV_RADIUS_GATEWAY)
        .map_or_else(
            || pi_plugin_gateways::radius::DEFAULT_RADIUS_GATEWAY.to_owned(),
            |url| pi_plugin_gateways::radius::normalize_radius_gateway_url(&url),
        );
    let default_legacy = legacy_radius_gateway_config(stored_credentials, "radius");
    let default_models = pi_plugin_gateways::radius::resolve_radius_models(
        "radius",
        &default_gateway,
        config.radius_cached_models.get("radius").cloned(),
        default_legacy.as_ref(),
    );
    let default_all = pi_plugin_gateways::radius::resolve_radius_dynamic_all_models(
        "radius",
        config.radius_cached_all_models.get("radius").cloned(),
        default_legacy.as_ref(),
    );
    catalogs.insert(
        "radius".to_owned(),
        ("Radius".to_owned(), default_gateway, default_models),
    );
    dynamic_all.insert("radius".to_owned(), default_all);
    let mut model_options = pi_plugin_models::ModelsPluginOptions::programmatic();
    if let Some((label, content)) = &config.models_document {
        model_options = model_options.with_models_document(label, content);
    }
    for (id, value) in &config.provider_model_configs {
        model_options = model_options.extension_provider_config(id.clone(), value.clone());
    }
    if let Ok(models_file) = pi_plugin_models::ModelsPlugin::load(model_options) {
        for (id, name, base_url) in models_file.radius_oauth_providers() {
            let gateway = pi_plugin_gateways::radius::gateway_from_base_url(&base_url);
            let legacy = legacy_radius_gateway_config(stored_credentials, id.as_str());
            let initial = pi_plugin_gateways::radius::resolve_radius_models(
                id.as_str(),
                &gateway,
                config.radius_cached_models.get(id.as_str()).cloned(),
                legacy.as_ref(),
            );
            let initial_all = pi_plugin_gateways::radius::resolve_radius_dynamic_all_models(
                id.as_str(),
                config.radius_cached_all_models.get(id.as_str()).cloned(),
                legacy.as_ref(),
            );
            catalogs.insert(id.to_string(), (name, gateway, initial));
            dynamic_all.insert(id.to_string(), initial_all);
        }
    }
    (catalogs, dynamic_all)
}

fn is_dedicated_builtin_provider(
    provider: &str,
    radius_catalogs: &BTreeMap<String, (String, String, Vec<pi_core::ModelSpec>)>,
) -> bool {
    matches!(
        provider,
        "amazon-bedrock"
            | "anthropic"
            | "google"
            | "google-vertex"
            | "github-copilot"
            | "mistral"
            | "azure-openai-responses"
            | "openrouter"
            | "openai"
            | "azure"
            | "radius"
    ) || radius_catalogs.contains_key(provider)
        || pi_plugin_gateways::gateway_definitions()
            .iter()
            .any(|definition| definition.id == provider)
}

fn configured_transport(
    config: &ProviderCatalogConfig,
) -> Result<Arc<dyn HttpTransport>, RuntimeError> {
    let mut transport_config = config.transport_config.clone();
    if transport_config.proxy.is_none() {
        transport_config.proxy = config.http_proxy.clone();
    }
    let transport = ReqwestTransport::with_config(transport_config)
        .map_err(|error| RuntimeError::Build(error.to_string()))?;
    Ok(Arc::new(transport))
}

fn builtin_source(
    config: &ProviderCatalogConfig,
    radius_gateways: &BTreeMap<String, String>,
    provider: &str,
) -> Arc<dyn pi_provider::CredentialSource> {
    builtin_credential_source(
        config.credentials.clone(),
        radius_gateways,
        config.env_lookup.clone(),
        provider,
        config.selected_api_key(provider),
    )
}

fn stored_secret(
    stored_credentials: &BTreeMap<String, StoredCredential>,
    provider: &str,
) -> Option<String> {
    stored_credentials
        .get(provider)
        .and_then(StoredCredential::secret)
        .map(str::to_owned)
}
