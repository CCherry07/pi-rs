use std::sync::Arc;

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
use pi_provider::{HttpTransport, ReqwestTransport};
use pi_runtime::{PiRuntimeBuilder, RuntimeError};

use crate::Config;
use crate::configuration::{codex_transport_options, provider_transport_config};
use crate::credentials::{StoredCredential, StoredCredentialSource, raw_metadata};

pub(crate) struct BuiltinProviderSet {
    transport: Arc<dyn HttpTransport>,
    codex_transport_options: CodexTransportOptions,
    stored_credentials: std::collections::BTreeMap<String, StoredCredential>,
    openrouter_catalog: Vec<pi_core::ModelSpec>,
    radius_catalogs: std::collections::BTreeMap<String, (String, String, Vec<pi_core::ModelSpec>)>,
    models_snapshot: Option<pi_plugin_models::ModelsPlugin>,
    provider_config: OpenAiCompatibleConfig,
    stored_anthropic: Option<StoredCredential>,
    stored_google: Option<StoredCredential>,
    stored_google_vertex: Option<StoredCredential>,
    stored_xai: Option<StoredCredential>,
    stored_mistral: Option<StoredCredential>,
    stored_azure: Option<StoredCredential>,
    stored_openrouter: Option<StoredCredential>,
    stored_copilot: Option<(String, GitHubCopilotStoredMetadata)>,
    stored_bedrock: Option<StoredCredential>,
    codex_credentials: CodexCredentials,
}

impl BuiltinProviderSet {
    pub(crate) fn prepare(config: &Config) -> Result<Self, RuntimeError> {
        Self::load(config, None, configured_transport(config)?)
    }

    pub(crate) async fn prepare_with_catalog(
        config: &mut Config,
        dynamic: Option<&crate::dynamic_providers::DynamicProviderCandidate>,
    ) -> Result<Self, RuntimeError> {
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
        let result = providers.refresh_openrouter(config).await;
        if let Err(message) = result {
            config
                .settings_diagnostics
                .push(pi_runtime::ResourceDiagnostic {
                    kind: pi_runtime::DiagnosticKind::Warning,
                    message,
                    path: config.agent_dir.join("models.json"),
                });
        }
        for message in providers.refresh_radius_catalogs(config).await {
            config
                .settings_diagnostics
                .push(pi_runtime::ResourceDiagnostic {
                    kind: pi_runtime::DiagnosticKind::Warning,
                    message,
                    path: config.agent_dir.join("models.json"),
                });
        }
        Ok(providers)
    }

    async fn refresh_radius_catalogs(&mut self, config: &Config) -> Vec<String> {
        use pi_provider::CredentialSource;

        let offline = is_offline(config);
        let models = self
            .models_snapshot
            .as_ref()
            .expect("catalog refresh follows model snapshot preparation")
            .clone();
        for (id, name, base_url) in models.radius_oauth_providers() {
            let gateway = pi_plugin_gateways::radius::gateway_from_base_url(&base_url);
            let legacy = legacy_radius_gateway_config(&self.stored_credentials, id.as_str());
            let initial = pi_plugin_gateways::radius::initial_radius_models(
                &config.agent_dir,
                id.as_str(),
                &gateway,
                legacy.as_ref(),
            );
            self.radius_catalogs
                .insert(id.to_string(), (name, gateway, initial));
        }

        let (_, signal) = pi_core::AbortHandle::new();
        let mut warnings = Vec::new();
        let entries = self
            .radius_catalogs
            .iter()
            .map(|(id, (name, gateway, _))| (id.clone(), name.clone(), gateway.clone()))
            .collect::<Vec<_>>();
        for (id, name, gateway) in entries {
            let route = match models
                .catalog_request_config(&pi_core::ProviderId::new(&id), &signal)
                .await
            {
                Ok(route) => route,
                Err(error) => {
                    warnings.push(error);
                    continue;
                }
            };
            let key = match route.api_key {
                Some(key) => Some(key),
                None => match StoredCredentialSource::new(
                    &config.agent_dir,
                    &id,
                    selected_api_key(config, &id),
                    vec![("RADIUS_API_KEY".into(), pi_provider::CredentialKind::ApiKey)],
                )
                .resolve(&signal)
                .await
                {
                    Ok(cred) => cred.map(|value| value.secret),
                    Err(error) => {
                        warnings.push(error.to_string());
                        continue;
                    }
                },
            };
            let legacy = legacy_radius_gateway_config(&self.stored_credentials, &id);
            match pi_plugin_gateways::radius::refresh_radius_catalog(
                pi_plugin_gateways::radius::RadiusCatalogRefresh {
                    agent_dir: &config.agent_dir,
                    provider_id: &id,
                    gateway: &gateway,
                    api_key: key.as_deref(),
                    headers: &route.headers,
                    proxy: config.runtime_settings.http_proxy.as_deref(),
                    offline,
                    legacy_gateway_config: legacy.as_ref(),
                },
            )
            .await
            {
                Ok(refreshed) => {
                    self.radius_catalogs.insert(id, (name, gateway, refreshed));
                }
                Err(error) => warnings.push(error),
            }
        }
        warnings
    }

    async fn refresh_openrouter(&mut self, config: &Config) -> Result<(), String> {
        use pi_provider::CredentialSource;
        if is_offline(config) {
            return Ok(());
        }
        let (_, signal) = pi_core::AbortHandle::new();
        let models = self
            .models_snapshot
            .as_ref()
            .expect("catalog refresh follows model snapshot preparation");
        let route = models
            .catalog_request_config(&"openrouter".into(), &signal)
            .await?;
        let key = match route.api_key {
            Some(key) => Some(key),
            None => StoredCredentialSource::new(
                &config.agent_dir,
                "openrouter",
                selected_api_key(config, "openrouter"),
                vec![(
                    "OPENROUTER_API_KEY".into(),
                    pi_provider::CredentialKind::ApiKey,
                )],
            )
            .resolve(&signal)
            .await
            .map_err(|error| error.to_string())?
            .map(|value| value.secret),
        };
        let Some(key) = key else {
            return Ok(());
        };
        self.openrouter_catalog = pi_plugin_openrouter::refresh_account_catalog(
            route
                .base_url
                .as_deref()
                .unwrap_or(pi_plugin_openrouter::OPENROUTER_BASE_URL),
            &key,
            &route.headers,
            config.runtime_settings.http_proxy.as_deref(),
            self.openrouter_catalog.clone(),
        )
        .await?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn prepare_for_test(
        config: &Config,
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
        config: &Config,
        codex_override: Option<CodexCredentials>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, RuntimeError> {
        let codex_transport_options = codex_transport_options(&config.runtime_settings);
        let stored_credentials =
            crate::credentials::read_credentials(&config.agent_dir.join("auth.json"))
                .map_err(RuntimeError::Build)?;
        let load = |provider: &str| stored_credentials.get(provider).cloned();
        let stored_anthropic = load("anthropic");
        let stored_google = load("google");
        let stored_google_vertex = load("google-vertex");
        let stored_xai = load("xai");
        let stored_mistral = load("mistral");
        let stored_azure = load("azure").or_else(|| load("azure-openai-responses"));
        let stored_openrouter = load("openrouter");
        let stored_copilot = load("github-copilot").and_then(|credential| {
            let token = credential.secret()?.to_owned();
            let (StoredCredential::ApiKey { extra, .. } | StoredCredential::Oauth { extra, .. }) =
                &credential;
            Some((
                token,
                GitHubCopilotStoredMetadata::from_extensions(
                    credential.is_oauth(),
                    &raw_metadata(extra),
                ),
            ))
        });
        let stored_bedrock = load("amazon-bedrock");
        let stored_codex = load("openai-codex");
        let selected = load(&config.provider);
        let effective_api_key = config.api_key.clone().or_else(|| {
            selected
                .as_ref()
                .and_then(StoredCredential::secret)
                .map(str::to_string)
        });
        let provider_config = effective_api_key
            .as_ref()
            .map_or_else(
                || OpenAiCompatibleConfig::without_api_key(&config.base_url),
                |api_key| OpenAiCompatibleConfig::new(&config.base_url, api_key),
            )
            .provider_id(config.provider.clone());
        let codex_credentials = codex_override.unwrap_or_else(|| {
            stored_codex
                .as_ref()
                .and_then(StoredCredential::secret)
                .map(CodexCredentials::from_access_token)
                .unwrap_or_else(CodexCredentials::discover)
        });
        let mut radius_catalogs = std::collections::BTreeMap::new();
        let default_gateway = pi_plugin_gateways::radius::radius_gateway_url();
        let default_legacy = legacy_radius_gateway_config(&stored_credentials, "radius");
        let default_models = pi_plugin_gateways::radius::initial_radius_models(
            &config.agent_dir,
            "radius",
            &default_gateway,
            default_legacy.as_ref(),
        );
        radius_catalogs.insert(
            "radius".to_owned(),
            ("Radius".to_owned(), default_gateway, default_models),
        );
        if let Ok(models_file) = pi_plugin_models::ModelsPlugin::load(
            pi_plugin_models::ModelsPluginOptions::for_agent_dir(&config.agent_dir),
        ) {
            for (id, name, base_url) in models_file.radius_oauth_providers() {
                let gateway = pi_plugin_gateways::radius::gateway_from_base_url(&base_url);
                let legacy = legacy_radius_gateway_config(&stored_credentials, id.as_str());
                let initial = pi_plugin_gateways::radius::initial_radius_models(
                    &config.agent_dir,
                    id.as_str(),
                    &gateway,
                    legacy.as_ref(),
                );
                radius_catalogs.insert(id.to_string(), (name, gateway, initial));
            }
        }
        Ok(Self {
            transport,
            codex_transport_options,
            openrouter_catalog: pi_plugin_openrouter::openrouter_models(),
            radius_catalogs,
            models_snapshot: None,
            stored_credentials,
            provider_config,
            stored_anthropic,
            stored_google,
            stored_google_vertex,
            stored_xai,
            stored_mistral,
            stored_azure,
            stored_openrouter,
            stored_copilot,
            stored_bedrock,
            codex_credentials,
        })
    }

    /// Coding supplies credential sources; the provider plugin owns typed catalogs and protocols.
    pub(crate) fn model_options(&self, config: &Config) -> pi_plugin_models::ModelsPluginOptions {
        use pi_provider::CredentialKind;
        use std::collections::BTreeMap;

        let agent_dir = config.agent_dir.clone();
        let mut options = pi_plugin_models::ModelsPluginOptions::for_agent_dir(&config.agent_dir)
            .with_builtin_specialized_models()
            .credential_source_factory(move |id| {
                StoredCredentialSource::builtin(&agent_dir, id.as_str(), None)
            });
        let mut environments = BTreeMap::from([
            ("openai".to_owned(), vec!["OPENAI_API_KEY"]),
            ("openrouter".to_owned(), vec!["OPENROUTER_API_KEY"]),
            ("github-copilot".to_owned(), vec!["COPILOT_GITHUB_TOKEN"]),
            ("typesafe".to_owned(), vec!["TYPESAFE_API_KEY"]),
            ("radius".to_owned(), vec!["RADIUS_API_KEY"]),
            (
                "cloudflare-workers-ai".to_owned(),
                vec!["CLOUDFLARE_API_KEY", "CLOUDFLARE_API_TOKEN"],
            ),
        ]);
        for id in self.radius_catalogs.keys() {
            environments
                .entry(id.clone())
                .or_insert_with(|| vec!["RADIUS_API_KEY"]);
        }
        for id in self.stored_credentials.keys() {
            environments.entry(id.clone()).or_default();
        }
        environments.entry(config.provider.clone()).or_default();
        for (id, variables) in environments {
            let explicit = selected_api_key(config, &id);
            // Match the host's availability snapshot without running secret commands
            // or refreshing OAuth. Specialized builtins require API-key credentials.
            let available = explicit.as_ref().is_some_and(|key| !key.trim().is_empty())
                || variables
                    .iter()
                    .any(|key| std::env::var(key).is_ok_and(|value| !value.trim().is_empty()))
                || self.stored_credentials.get(&id).is_some_and(|credential| {
                    !credential.is_oauth() && credential.secret().is_some()
                });
            let environment = variables
                .into_iter()
                .map(|key| (key.to_owned(), CredentialKind::ApiKey))
                .collect();
            options = options.credential_source(
                id.clone(),
                Arc::new(StoredCredentialSource::new(
                    &config.agent_dir,
                    &id,
                    explicit,
                    environment,
                )),
                available,
            );
        }
        if let Some(key) = &config.api_key {
            options = options.runtime_api_key(config.provider.clone(), key.clone());
        }
        options
    }

    pub(crate) fn models_snapshot(&self) -> Option<pi_plugin_models::ModelsPlugin> {
        self.models_snapshot.clone()
    }

    pub(crate) fn transport(&self) -> Arc<dyn HttpTransport> {
        Arc::clone(&self.transport)
    }

    pub(crate) fn register(self, builder: PiRuntimeBuilder, config: &Config) -> PiRuntimeBuilder {
        let Self {
            transport,
            codex_transport_options,
            provider_config,
            stored_anthropic,
            stored_google,
            stored_google_vertex,
            stored_xai,
            stored_mistral,
            stored_azure,
            stored_openrouter,
            stored_copilot,
            stored_bedrock,
            codex_credentials,
            stored_credentials,
            openrouter_catalog,
            radius_catalogs,
            ..
        } = self;
        let codex_source = StoredCredentialSource::builtin(
            &config.agent_dir,
            "openai-codex",
            selected_api_key(config, "openai-codex"),
        );
        let xai_source = StoredCredentialSource::builtin(
            &config.agent_dir,
            "xai",
            selected_api_key(config, "xai"),
        );
        let anthropic_source = StoredCredentialSource::builtin(
            &config.agent_dir,
            "anthropic",
            selected_api_key(config, "anthropic"),
        );
        let copilot_source = StoredCredentialSource::builtin(
            &config.agent_dir,
            "github-copilot",
            selected_api_key(config, "github-copilot"),
        );
        let google_source = StoredCredentialSource::builtin(
            &config.agent_dir,
            "google",
            selected_api_key(config, "google"),
        );
        let google_vertex_source = StoredCredentialSource::builtin_with_precedence(
            &config.agent_dir,
            "google-vertex",
            selected_api_key(config, "google-vertex"),
            crate::credentials::CredentialPrecedence::StoredFirst,
        );
        let mistral_source = StoredCredentialSource::builtin(
            &config.agent_dir,
            "mistral",
            selected_api_key(config, "mistral"),
        );
        let azure_source = StoredCredentialSource::builtin(
            &config.agent_dir,
            "azure",
            selected_api_key(config, "azure")
                .or_else(|| selected_api_key(config, "azure-openai-responses")),
        );
        let azure_compatibility_source = StoredCredentialSource::builtin(
            &config.agent_dir,
            "azure-openai-responses",
            selected_api_key(config, "azure-openai-responses")
                .or_else(|| selected_api_key(config, "azure")),
        );
        let openrouter_source = StoredCredentialSource::builtin(
            &config.agent_dir,
            "openrouter",
            selected_api_key(config, "openrouter"),
        );
        let bedrock_source = StoredCredentialSource::builtin_with_precedence(
            &config.agent_dir,
            "amazon-bedrock",
            selected_api_key(config, "amazon-bedrock"),
            crate::credentials::CredentialPrecedence::StoredFirst,
        );
        let builder = if config.provider == "openai-codex" {
            let credentials = codex_credentials.clone();
            let codex_source = Arc::clone(&codex_source);
            let transport = Arc::clone(&transport);
            let transport_options = codex_transport_options.clone();
            builder.provider_plugin_factory(move || {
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
        } else if config.provider == "xai" {
            let api_key = config.api_key.clone();
            let selected_xai = stored_xai.clone();
            let xai_source = Arc::clone(&xai_source);
            let transport = Arc::clone(&transport);
            builder.provider_plugin_factory(move || {
                (match &api_key {
                    Some(api_key) => {
                        XAiPlugin::new_with_transport(Some(api_key.clone()), Arc::clone(&transport))
                    }
                    None => XAiPlugin::from_stored_with_transport(
                        selected_xai
                            .as_ref()
                            .and_then(StoredCredential::secret)
                            .map(str::to_string),
                        Arc::clone(&transport),
                    ),
                })
                .with_credential_source(Arc::clone(&xai_source), Arc::clone(&transport))
            })
        } else if matches!(
            config.provider.as_str(),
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
        ) || radius_catalogs.contains_key(&config.provider)
            || pi_plugin_gateways::gateway_definitions()
                .iter()
                .any(|definition| definition.id == config.provider)
        {
            builder
        } else {
            builder.try_provider_plugin_factory({
                let provider_config = provider_config.clone();
                let transport = Arc::clone(&transport);
                move || {
                    OpenAiCompatiblePlugin::with_transport(
                        provider_config.clone(),
                        Arc::clone(&transport),
                    )
                }
            })
        };
        let openai_key = selected_api_key(config, "openai")
            .or_else(|| std::env::var("OPENAI_API_KEY").ok())
            .or_else(|| {
                stored_credentials
                    .get("openai")
                    .and_then(StoredCredential::secret)
                    .map(str::to_owned)
            });
        let openai_source = StoredCredentialSource::builtin(
            &config.agent_dir,
            "openai",
            selected_api_key(config, "openai"),
        );
        let builder = builder.try_provider_plugin_factory({
            let transport = Arc::clone(&transport);
            move || {
                pi_plugin_openai::OpenAiPlugin::from_stored_with_transport(
                    openai_key.clone(),
                    Arc::clone(&openai_source),
                    Arc::clone(&transport),
                )
            }
        });
        let explicit_api_key = selected_api_key(config, "anthropic");
        let builder = builder.provider_plugin_factory({
            let transport = Arc::clone(&transport);
            move || {
                (match &explicit_api_key {
                    Some(api_key) => AnthropicPlugin::with_api_key_and_transport(
                        api_key.clone(),
                        Arc::clone(&transport),
                    ),
                    None => AnthropicPlugin::from_stored_with_transport(
                        stored_anthropic.as_ref().and_then(|credential| {
                            credential
                                .secret()
                                .map(|secret| (secret, credential.is_oauth()))
                        }),
                        Arc::clone(&transport),
                    ),
                })
                .with_credential_source(Arc::clone(&anthropic_source), Arc::clone(&transport))
            }
        });
        let builder = if config.provider == "openai-codex" {
            builder
        } else {
            let transport = Arc::clone(&transport);
            let transport_options = codex_transport_options;
            builder.provider_plugin_factory(move || {
                OpenAiCodexPlugin::with_transport_options(
                    codex_credentials.clone(),
                    Arc::clone(&transport),
                    transport_options.clone(),
                )
                .with_credential_source(
                    Arc::clone(&codex_source),
                    Arc::clone(&transport),
                    transport_options.clone(),
                )
            })
        };
        let builder = if config.provider == "xai" {
            builder
        } else {
            let stored_xai = stored_xai.clone();
            let transport = Arc::clone(&transport);
            builder.provider_plugin_factory(move || {
                XAiPlugin::from_stored_with_transport(
                    stored_xai
                        .as_ref()
                        .and_then(StoredCredential::secret)
                        .map(str::to_string),
                    Arc::clone(&transport),
                )
                .with_credential_source(Arc::clone(&xai_source), Arc::clone(&transport))
            })
        };
        let explicit_api_key = selected_api_key(config, "google");
        let builder = builder.try_provider_plugin_factory({
            let transport = Arc::clone(&transport);
            move || {
                (match &explicit_api_key {
                    Some(api_key) => GooglePlugin::new_with_transport(
                        Some(api_key.clone()),
                        Arc::clone(&transport),
                    ),
                    None => GooglePlugin::from_stored_with_transport(
                        stored_google
                            .as_ref()
                            .and_then(StoredCredential::secret)
                            .map(str::to_owned),
                        Arc::clone(&transport),
                    ),
                })
                .map(|plugin| {
                    plugin
                        .with_credential_source(Arc::clone(&google_source), Arc::clone(&transport))
                })
            }
        });
        let explicit_api_key = selected_api_key(config, "google-vertex");
        let builder = builder.try_provider_plugin_factory({
            let transport = Arc::clone(&transport);
            move || {
                (match &explicit_api_key {
                    Some(api_key) => GoogleVertexPlugin::new_with_transport(
                        Some(api_key.clone()),
                        Arc::clone(&transport),
                    ),
                    None => GoogleVertexPlugin::from_stored_with_environment_and_transport(
                        stored_google_vertex
                            .as_ref()
                            .and_then(StoredCredential::secret)
                            .map(str::to_owned),
                        stored_google_vertex
                            .as_ref()
                            .and_then(StoredCredential::environment)
                            .cloned()
                            .unwrap_or_default(),
                        Arc::clone(&transport),
                    ),
                })
                .map(|plugin| {
                    plugin.with_ambient_credential_source(
                        Arc::clone(&google_vertex_source),
                        Arc::clone(&transport),
                    )
                })
            }
        });
        let explicit_api_key = selected_api_key(config, "mistral");
        let builder = builder.try_provider_plugin_factory({
            let transport = Arc::clone(&transport);
            move || {
                (match &explicit_api_key {
                    Some(api_key) => MistralPlugin::new_with_transport(
                        Some(api_key.clone()),
                        Arc::clone(&transport),
                    ),
                    None => MistralPlugin::from_stored_with_transport(
                        stored_mistral
                            .as_ref()
                            .and_then(StoredCredential::secret)
                            .map(str::to_owned),
                        Arc::clone(&transport),
                    ),
                })
                .map(|plugin| {
                    plugin
                        .with_credential_source(Arc::clone(&mistral_source), Arc::clone(&transport))
                })
            }
        });
        let explicit_api_key = selected_api_key(config, "azure")
            .or_else(|| selected_api_key(config, "azure-openai-responses"));
        let builder = builder.try_provider_plugin_factory({
            let transport = Arc::clone(&transport);
            move || {
                (match &explicit_api_key {
                    Some(api_key) => AzureOpenAiPlugin::new_with_transport(
                        Some(api_key.clone()),
                        Arc::clone(&transport),
                    ),
                    None => AzureOpenAiPlugin::from_stored_with_transport(
                        stored_azure
                            .as_ref()
                            .and_then(StoredCredential::secret)
                            .map(str::to_owned),
                        Arc::clone(&transport),
                    ),
                })
                .map(|plugin| {
                    plugin.with_credential_sources(
                        Arc::clone(&azure_source),
                        Arc::clone(&azure_compatibility_source),
                        Arc::clone(&transport),
                    )
                })
            }
        });
        let explicit_api_key = selected_api_key(config, "openrouter");
        let builder = builder.try_provider_plugin_factory({
            let transport = Arc::clone(&transport);
            move || {
                (match &explicit_api_key {
                    Some(api_key) => OpenRouterPlugin::new_with_transport(
                        Some(api_key.clone()),
                        Arc::clone(&transport),
                    ),
                    None => OpenRouterPlugin::from_stored_with_transport(
                        stored_openrouter
                            .as_ref()
                            .and_then(StoredCredential::secret)
                            .map(str::to_owned),
                        Arc::clone(&transport),
                    ),
                })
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
        let explicit_token = selected_api_key(config, "github-copilot");
        let builder = builder.try_provider_plugin_factory({
            let transport = Arc::clone(&transport);
            move || {
                (match &explicit_token {
                    Some(token) => GitHubCopilotPlugin::new_with_transport(
                        Some(token.clone()),
                        None,
                        Arc::clone(&transport),
                    ),
                    None => GitHubCopilotPlugin::from_stored_catalog_with_transport(
                        stored_copilot
                            .as_ref()
                            .map(|(token, metadata)| metadata.credential(token)),
                        Arc::clone(&transport),
                    ),
                })
                .map(|plugin| {
                    plugin
                        .with_credential_source(Arc::clone(&copilot_source), Arc::clone(&transport))
                })
            }
        });
        let mut builder = builder;
        for definition in pi_plugin_gateways::gateway_definitions() {
            let stored = stored_credentials.get(&definition.id);
            let explicit = selected_api_key(config, &definition.id);
            let mut available = explicit.is_some()
                || stored.and_then(StoredCredential::secret).is_some()
                || definition
                    .environment
                    .iter()
                    .any(|key| std::env::var(key).is_ok_and(|value| !value.trim().is_empty()));
            if definition.id.starts_with("cloudflare-") {
                for key in ["CLOUDFLARE_ACCOUNT_ID", "CLOUDFLARE_GATEWAY_ID"] {
                    if key == "CLOUDFLARE_GATEWAY_ID" && definition.id != "cloudflare-ai-gateway" {
                        continue;
                    }
                    available &= stored
                        .and_then(StoredCredential::environment)
                        .and_then(|env| env.get(key))
                        .is_some()
                        || std::env::var(key).is_ok_and(|value| !value.trim().is_empty());
                }
            }
            let source: Arc<dyn pi_provider::CredentialSource> =
                Arc::new(StoredCredentialSource::new(
                    &config.agent_dir,
                    &definition.id,
                    explicit,
                    definition
                        .environment
                        .iter()
                        .map(|key| (key.clone(), pi_provider::CredentialKind::ApiKey))
                        .collect(),
                ));
            let transport = Arc::clone(&transport);
            builder = builder.provider_plugin_factory(move || {
                pi_plugin_gateways::GatewayPlugin::new(
                    definition,
                    Arc::clone(&source),
                    available,
                    Arc::clone(&transport),
                )
            });
        }
        for (id, (name, gateway, models)) in radius_catalogs {
            let initial_key = selected_api_key(config, &id)
                .or_else(|| {
                    std::env::var("RADIUS_API_KEY")
                        .ok()
                        .filter(|value| !value.trim().is_empty())
                })
                .or_else(|| {
                    stored_credentials
                        .get(&id)
                        .and_then(StoredCredential::secret)
                        .map(str::to_owned)
                });
            let source: Arc<dyn pi_provider::CredentialSource> =
                Arc::new(StoredCredentialSource::new(
                    &config.agent_dir,
                    &id,
                    selected_api_key(config, &id),
                    vec![("RADIUS_API_KEY".into(), pi_provider::CredentialKind::ApiKey)],
                ));
            let transport = Arc::clone(&transport);
            builder = builder.try_provider_plugin_factory(move || {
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
        let explicit_token = selected_api_key(config, "amazon-bedrock");
        builder.try_provider_plugin_factory(move || {
            let token = explicit_token.clone().or_else(|| {
                stored_bedrock
                    .as_ref()
                    .and_then(StoredCredential::secret)
                    .map(str::to_owned)
            });
            let environment = stored_bedrock
                .as_ref()
                .and_then(StoredCredential::environment)
                .cloned()
                .unwrap_or_default();
            AmazonBedrockPlugin::from_stored_with_transport(
                token,
                environment,
                Arc::clone(&transport),
            )
            .map(|plugin| {
                plugin.with_ambient_credential_source(
                    Arc::clone(&bedrock_source),
                    Arc::clone(&transport),
                )
            })
        })
    }
}

fn configured_transport(config: &Config) -> Result<Arc<dyn HttpTransport>, RuntimeError> {
    let transport =
        ReqwestTransport::with_config(provider_transport_config(&config.runtime_settings))
            .map_err(|error| RuntimeError::Build(error.to_string()))?;
    Ok(Arc::new(transport))
}

fn selected_api_key(config: &Config, provider: &str) -> Option<String> {
    (config.provider == provider)
        .then(|| config.api_key.clone())
        .flatten()
}

fn legacy_radius_gateway_config(
    stored: &std::collections::BTreeMap<String, StoredCredential>,
    provider: &str,
) -> Option<serde_json::Value> {
    let Some(StoredCredential::Oauth { extra, .. }) = stored.get(provider) else {
        return None;
    };
    extra.get("gatewayConfig").cloned()
}

fn is_offline(config: &Config) -> bool {
    config.offline
        || std::env::var("PI_OFFLINE").is_ok_and(|value| {
            value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
        })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use pi_core::{AbortHandle, ModelSelection, ProviderId, ThinkingLevel};
    use pi_provider::{HttpResponse, TransportError};
    use pi_runtime::{PiRuntime, RuntimeCompletionRequest};
    use serde_json::{json, value::RawValue};

    use super::*;

    #[derive(Default)]
    struct Capture(Mutex<Option<(String, BTreeMap<String, String>)>>);

    #[async_trait]
    impl HttpTransport for Capture {
        async fn post_json(
            &self,
            url: &str,
            headers: &BTreeMap<String, String>,
            _body: &Arc<RawValue>,
            _signal: pi_core::AbortSignal,
        ) -> Result<HttpResponse, TransportError> {
            *self.0.lock().unwrap() = Some((url.to_string(), headers.clone()));
            Err(TransportError::Request("captured without network".into()))
        }
    }

    #[test]
    fn invalid_transport_precedes_malformed_credentials_during_preparation() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("auth.json"), "not json").unwrap();
        let mut config = crate::test_support::app_config(directory.path(), None);
        config.runtime_settings.http_proxy = Some("http://[".into());
        for result in [
            BuiltinProviderSet::prepare(&config),
            BuiltinProviderSet::prepare_for_test(&config, Some(CodexCredentials::default()), None),
        ] {
            let error = match result {
                Ok(_) => panic!("invalid proxy must reject preparation"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains("invalid HTTP proxy"), "{error}");
            assert!(!error.contains("auth.json"), "{error}");
        }
        config.runtime_settings.http_proxy = None;
        let error = match BuiltinProviderSet::prepare(&config) {
            Ok(_) => panic!("malformed credentials must reject preparation"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("auth.json"), "{error}");
    }

    #[tokio::test]
    async fn builtin_provider_factories_preserve_order_credentials_and_reload() {
        const CHILD: &str = "PI_PROVIDER_FACTORY_TEST";
        let Ok(mode) = std::env::var(CHILD) else {
            // Environment precedence is process-global; isolate it without unsafe
            // mutation or a lock that unrelated provider tests do not acquire.
            let temporary = tempfile::tempdir().unwrap();
            for mode in ["stored", "environment", "environment-only", "missing"] {
                let mut command = std::process::Command::new(std::env::current_exe().unwrap());
                command
                    .arg("--exact")
                    .arg("builtin_providers::tests::builtin_provider_factories_preserve_order_credentials_and_reload")
                    .arg("--nocapture")
                    .env_clear()
                    .env("TMPDIR", temporary.path())
                    .env("TMP", temporary.path())
                    .env("TEMP", temporary.path())
                    .env("HOME", temporary.path())
                    .env("USERPROFILE", temporary.path())
                    .env(CHILD, mode)
                    .env("AZURE_OPENAI_BASE_URL", "https://azure.example/openai/v1")
                    .env("AWS_REGION", "us-east-1")
                    .env("AWS_EC2_METADATA_DISABLED", "true");
                // Windows still needs its OS location, not the caller's provider environment.
                if let Some(system_root) = std::env::var_os("SystemRoot") {
                    command.env("SystemRoot", system_root);
                }
                if matches!(mode, "environment" | "environment-only") {
                    for name in [
                        "ANTHROPIC_API_KEY",
                        "GEMINI_API_KEY",
                        "GOOGLE_CLOUD_API_KEY",
                        "XAI_API_KEY",
                        "MISTRAL_API_KEY",
                        "AZURE_OPENAI_API_KEY",
                        "OPENROUTER_API_KEY",
                        "COPILOT_GITHUB_TOKEN",
                        "AWS_BEARER_TOKEN_BEDROCK",
                        "RADIUS_API_KEY",
                    ] {
                        command.env(name, "environment-key");
                    }
                }
                let output = command.output().unwrap();
                assert!(
                    output.status.success(),
                    "{mode}: {}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        let providers = [
            ("anthropic", "x-api-key"),
            ("google", "x-goog-api-key"),
            ("google-vertex", "x-goog-api-key"),
            ("xai", "Authorization"),
            ("mistral", "Authorization"),
            ("azure-openai-responses", "api-key"),
            ("openrouter", "Authorization"),
            ("github-copilot", "Authorization"),
            ("radius", "Authorization"),
            ("amazon-bedrock", "Authorization"),
        ];
        let mut credentials = providers
            .iter()
            .map(|(id, _)| (*id, json!({"type":"api_key", "key":"stored-key"})))
            .collect::<BTreeMap<_, _>>();
        credentials.insert(
            "github-copilot",
            json!({
                "type":"oauth", "access":"stored-key", "refresh":"refresh", "expires":9_007_199_254_740_991_u64,
                "enterpriseUrl":"github.example.com", "availableModelIds":["gemini-3.8-flash"],
            }),
        );
        if matches!(mode.as_str(), "environment-only" | "missing") {
            credentials.clear();
        }
        std::fs::write(
            directory.path().join("auth.json"),
            serde_json::to_vec(&credentials).unwrap(),
        )
        .unwrap();
        for selected in providers
            .iter()
            .map(|(id, _)| *id)
            .chain(["openai-compatible", "openai-codex"])
        {
            for explicit in [None, Some("explicit-key".to_string())] {
                let mut config = Config::new(directory.path().into(), directory.path().into());
                config.provider = selected.into();
                config.api_key = explicit.clone();
                let capture = Arc::new(Capture::default());
                let transport: Arc<dyn HttpTransport> = capture.clone();
                let prepared = BuiltinProviderSet::prepare_for_test(
                    &config,
                    Some(CodexCredentials::default()),
                    Some(transport.clone()),
                )
                .unwrap();
                assert!(Arc::ptr_eq(&prepared.transport(), &transport));
                let runtime = prepared
                    .register(
                        PiRuntime::builder().agent_options(pi_agent::AgentOptions {
                            provider_id: ProviderId::new("anthropic"),
                            model_id: pi_core::ModelId::new("claude-sonnet-4-5"),
                            ..pi_agent::AgentOptions::default()
                        }),
                        &config,
                    )
                    .build()
                    .unwrap();
                let mut expected = vec![
                    "openai-provider",
                    "anthropic-provider",
                    "openai-codex-provider",
                    "xai-provider",
                    "google-provider",
                    "google-vertex-provider",
                    "mistral-provider",
                    "azure-openai-provider",
                    "openrouter-provider",
                    "github-copilot-provider",
                    "amazon-bedrock-provider",
                ];
                match selected {
                    "openai-compatible" => expected.insert(0, "openai-compatible-provider"),
                    "openai-codex" | "xai" => {
                        let id = if selected == "xai" {
                            "xai-provider"
                        } else {
                            "openai-codex-provider"
                        };
                        expected.retain(|existing| *existing != id);
                        expected.insert(0, id);
                    }
                    _ => {}
                }
                let mut expected: Vec<String> = expected.into_iter().map(str::to_owned).collect();
                expected.pop(); // Bedrock follows independently registered gateways.
                expected.extend(
                    pi_plugin_gateways::gateway_definitions()
                        .iter()
                        .map(|definition| format!("{}-provider", definition.id)),
                );
                expected.push("radius-provider".into());
                expected.push("amazon-bedrock-provider".into());
                for reload in [false, true] {
                    if reload {
                        runtime.reload().await.unwrap();
                    }
                    assert_eq!(
                        runtime
                            .provider_plugin_order()
                            .iter()
                            .map(|id| id.as_str())
                            .collect::<Vec<_>>(),
                        expected
                    );
                    for (provider, header) in providers {
                        let overridden = provider == selected && explicit.is_some();
                        let expected_available = mode != "missing" || overridden;
                        assert_eq!(
                            runtime.provider_is_available(&ProviderId::new(provider)),
                            expected_available,
                            "{mode}: {provider}, selected {selected}, reload {reload}"
                        );
                        let available = runtime
                            .query_available_models_of_type(
                                pi_core::ModelType::Chat,
                                Some(&provider.into()),
                                AbortHandle::new().1,
                            )
                            .await
                            .unwrap();
                        assert_eq!(
                            !available.is_empty(),
                            expected_available,
                            "{mode}: {provider}, selected {selected}, reload {reload}"
                        );
                        if !expected_available {
                            continue;
                        }
                        let model = runtime
                            .models()
                            .into_iter()
                            .find(|model| model.provider.as_str() == provider)
                            .unwrap();
                        let request = RuntimeCompletionRequest {
                            system_prompt: "test".into(),
                            messages: Vec::new(),
                            model: Some(ModelSelection {
                                provider: model.provider,
                                model_id: model.id,
                            }),
                            thinking_level: ThinkingLevel::Off,
                            thinking_budgets: None,
                            max_output_tokens: Some(16),
                            cache_retention: None,
                            routing_session_id: None,
                        };
                        *capture.0.lock().unwrap() = None;
                        let (_, signal) = AbortHandle::new();
                        assert!(runtime.complete(request, signal).await.is_err());
                        let (url, headers) =
                            capture.0.lock().unwrap().take().unwrap_or_else(|| {
                                panic!("{provider} did not reach the transport")
                            });
                        let key = if overridden {
                            "explicit-key"
                        } else if mode == "environment-only"
                            || (mode == "environment"
                                && !matches!(provider, "google-vertex" | "amazon-bedrock"))
                        {
                            "environment-key"
                        } else {
                            "stored-key"
                        };
                        let expected_header = if header == "Authorization" {
                            format!("Bearer {key}")
                        } else {
                            key.into()
                        };
                        assert_eq!(
                            headers.get(header),
                            Some(&expected_header),
                            "{provider}, selected {selected}, reload {reload}"
                        );
                        if provider == "github-copilot" {
                            let models = runtime
                                .models()
                                .into_iter()
                                .filter(|model| model.provider.as_str() == provider)
                                .count();
                            // Registration is complete; account restrictions only
                            // narrow availability, never erase canonical models.
                            assert!(models > 1);
                            let available = runtime.available_models_of_type(
                                pi_core::ModelType::Chat,
                                Some(&provider.into()),
                            );
                            assert_eq!(
                                available.len(),
                                if mode == "stored" && !overridden {
                                    1
                                } else {
                                    models
                                }
                            );
                            assert_eq!(
                                runtime
                                    .query_available_models_of_type(
                                        pi_core::ModelType::Chat,
                                        Some(&provider.into()),
                                        AbortHandle::new().1,
                                    )
                                    .await
                                    .unwrap(),
                                available
                            );
                            assert_eq!(
                                url.starts_with("https://copilot-api.github.example.com/"),
                                !overridden && matches!(mode.as_str(), "stored" | "environment")
                            );
                        }
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn custom_radius_oauth_provider_refreshes_catalog_and_pkce_matches_rfc7636() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        assert_eq!(
            crate::pkce_s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = format!("http://{}", listener.local_addr().unwrap());
        let gateway_v1 = format!("{gateway}/v1");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 4096];
            let count = socket.read(&mut buffer).await.unwrap();
            let request = String::from_utf8_lossy(&buffer[..count]);
            assert!(request.starts_with("GET /v1/config "));
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer rad-oauth-token")
            );
            let body = json!({
                "baseUrl": gateway_v1,
                "models": [{
                    "id": "org-balanced",
                    "name": "Org Balanced",
                    "reasoning": true,
                    "input": ["text"],
                    "cost": {"input": 1.0, "output": 2.0, "cacheRead": 0.1, "cacheWrite": 0.0},
                    "contextWindow": 200000,
                    "maxTokens": 16000
                }]
            })
            .to_string();
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });

        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("models.json"),
            json!({
                "providers": {
                    "radius-org": {
                        "name": "Radius Org",
                        "baseUrl": format!("{gateway}/v1"),
                        "oauth": "radius"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            directory.path().join("auth.json"),
            json!({
                "radius-org": {
                    "type": "oauth",
                    "access": "rad-oauth-token",
                    "refresh": "rad-refresh-token",
                    "expires": 9_007_199_254_740_991_u64,
                    "oauthProvider": "radius",
                    "gatewayUrl": gateway
                }
            })
            .to_string(),
        )
        .unwrap();

        let mut config = Config::new(directory.path().into(), directory.path().into());
        let prepared = BuiltinProviderSet::prepare_with_catalog(&mut config, None)
            .await
            .unwrap();
        let models = prepared.models_snapshot().unwrap();
        let runtime = prepared
            .register(
                PiRuntime::builder().agent_options(pi_agent::AgentOptions {
                    provider_id: ProviderId::new("radius-org"),
                    model_id: pi_core::ModelId::new("org-balanced"),
                    ..pi_agent::AgentOptions::default()
                }),
                &config,
            )
            .provider_plugin(models)
            .build()
            .unwrap();

        server.await.unwrap();
        let spec = runtime
            .model(
                &ProviderId::new("radius-org"),
                &pi_core::ModelId::new("org-balanced"),
            )
            .expect("dynamic Radius model registered");
        assert_eq!(spec.api, "pi-messages");
        assert!(runtime.provider_is_available(&ProviderId::new("radius-org")));
        assert!(directory.path().join("models-store.json").exists());
    }

    #[tokio::test]
    async fn offline_prepare_with_catalog_skips_openrouter_network_refresh() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("auth.json"),
            json!({
                "openrouter": {
                    "type": "api_key",
                    "key": "offline-test-key"
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            directory.path().join("models.json"),
            json!({
                "providers": {
                    "openrouter": {
                        "baseUrl": "http://127.0.0.1:9/api/v1"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let mut config = Config::new(directory.path().into(), directory.path().into());
        config.offline = true;
        let prepared = BuiltinProviderSet::prepare_with_catalog(&mut config, None)
            .await
            .unwrap();
        assert!(config.settings_diagnostics.is_empty());
        assert!(prepared.stored_openrouter.is_some());
    }
}
