use std::collections::BTreeMap;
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
use pi_settings::SettingsValues;

use crate::Config;
use crate::auth::{
    CredentialPrecedence, StoredCredential, StoredCredentialSource, raw_metadata, read_credentials,
};
use crate::host::settings::{
    GenerationSettings, codex_transport_options, provider_transport_config,
};

use super::DynamicProviderCandidate;
use super::refresh::legacy_radius_gateway_config;

pub(crate) struct BuiltinProviderSet {
    pub(super) transport: Arc<dyn HttpTransport>,
    codex_transport_options: CodexTransportOptions,
    pub(super) stored_credentials: BTreeMap<String, StoredCredential>,
    pub(super) openrouter_catalog: Vec<pi_core::ModelSpec>,
    pub(super) radius_catalogs: BTreeMap<String, (String, String, Vec<pi_core::ModelSpec>)>,
    pub(super) models_snapshot: Option<pi_plugin_models::ModelsPlugin>,
    provider_config: OpenAiCompatibleConfig,
    stored_copilot: Option<(String, GitHubCopilotStoredMetadata)>,
    codex_credentials: CodexCredentials,
}

impl BuiltinProviderSet {
    pub(crate) fn prepare(
        config: &Config,
        settings: &SettingsValues,
    ) -> Result<Self, RuntimeError> {
        Self::load(config, settings, None, configured_transport(settings)?)
    }

    pub(crate) async fn prepare_with_catalog(
        config: &Config,
        settings: &mut GenerationSettings,
        dynamic: Option<&DynamicProviderCandidate>,
    ) -> Result<Self, RuntimeError> {
        let mut providers = Self::prepare(config, &settings.values)?;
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
        let models_path = config.agent_dir.join("models.json");
        if let Err(message) = providers.refresh_openrouter(config, &settings.values).await {
            settings.diagnostics.push(pi_runtime::ResourceDiagnostic {
                kind: pi_runtime::DiagnosticKind::Warning,
                message,
                path: models_path.clone(),
            });
        }
        for message in providers
            .refresh_radius_catalogs(config, &settings.values)
            .await
        {
            settings.diagnostics.push(pi_runtime::ResourceDiagnostic {
                kind: pi_runtime::DiagnosticKind::Warning,
                message,
                path: models_path.clone(),
            });
        }
        Ok(providers)
    }

    #[cfg(test)]
    pub(crate) fn prepare_for_test(
        config: &Config,
        settings: &SettingsValues,
        codex_override: Option<CodexCredentials>,
        transport: Option<Arc<dyn HttpTransport>>,
    ) -> Result<Self, RuntimeError> {
        let transport = match transport {
            Some(transport) => transport,
            None => configured_transport(settings)?,
        };
        Self::load(config, settings, codex_override, transport)
    }

    fn load(
        config: &Config,
        settings: &SettingsValues,
        codex_override: Option<CodexCredentials>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, RuntimeError> {
        let codex_transport_options = codex_transport_options(settings);
        let stored_credentials =
            read_credentials(&config.agent_dir.join("auth.json")).map_err(RuntimeError::Build)?;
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
            .api_key
            .clone()
            .or_else(|| stored_secret(&stored_credentials, &config.provider));
        let provider_config = effective_api_key
            .as_ref()
            .map_or_else(
                || OpenAiCompatibleConfig::without_api_key(&config.base_url),
                |api_key| OpenAiCompatibleConfig::new(&config.base_url, api_key),
            )
            .provider_id(config.provider.clone());
        let codex_credentials = codex_override.unwrap_or_else(|| {
            stored_credentials
                .get("openai-codex")
                .and_then(StoredCredential::secret)
                .map(CodexCredentials::from_access_token)
                .unwrap_or_else(CodexCredentials::discover)
        });
        let radius_catalogs = initial_radius_catalogs(config, &stored_credentials);

        Ok(Self {
            transport,
            codex_transport_options,
            openrouter_catalog: pi_plugin_openrouter::openrouter_models(),
            radius_catalogs,
            models_snapshot: None,
            stored_credentials,
            provider_config,
            stored_copilot,
            codex_credentials,
        })
    }

    /// Coding supplies credential sources; the provider plugin owns typed catalogs and protocols.
    pub(crate) fn model_options(&self, config: &Config) -> pi_plugin_models::ModelsPluginOptions {
        use pi_provider::CredentialKind;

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
            stored_copilot,
            codex_credentials,
            stored_credentials,
            openrouter_catalog,
            radius_catalogs,
            ..
        } = self;
        let codex_source = builtin_source(config, "openai-codex");
        let xai_source = builtin_source(config, "xai");

        let builder = register_selected_primary(
            builder,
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
        let builder = register_vendor_providers(
            builder,
            config,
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
            builder,
            config,
            transport,
            &stored_credentials,
            radius_catalogs,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn register_selected_primary(
    builder: PiRuntimeBuilder,
    config: &Config,
    transport: &Arc<dyn HttpTransport>,
    codex_transport_options: &CodexTransportOptions,
    codex_credentials: &CodexCredentials,
    codex_source: &Arc<dyn pi_provider::CredentialSource>,
    stored_credentials: &BTreeMap<String, StoredCredential>,
    xai_source: &Arc<dyn pi_provider::CredentialSource>,
    provider_config: &OpenAiCompatibleConfig,
    radius_catalogs: &BTreeMap<String, (String, String, Vec<pi_core::ModelSpec>)>,
) -> PiRuntimeBuilder {
    if config.provider == "openai-codex" {
        let credentials = codex_credentials.clone();
        let codex_source = Arc::clone(codex_source);
        let transport = Arc::clone(transport);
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
        let selected_xai = stored_secret(stored_credentials, "xai");
        let xai_source = Arc::clone(xai_source);
        let transport = Arc::clone(transport);
        builder.provider_plugin_factory(move || {
            (match &api_key {
                Some(api_key) => {
                    XAiPlugin::new_with_transport(Some(api_key.clone()), Arc::clone(&transport))
                }
                None => XAiPlugin::from_stored_with_transport(
                    selected_xai.clone(),
                    Arc::clone(&transport),
                ),
            })
            .with_credential_source(Arc::clone(&xai_source), Arc::clone(&transport))
        })
    } else if is_dedicated_builtin_provider(&config.provider, radius_catalogs) {
        builder
    } else {
        let provider_config = provider_config.clone();
        let transport = Arc::clone(transport);
        builder.try_provider_plugin_factory(move || {
            OpenAiCompatiblePlugin::with_transport(provider_config.clone(), Arc::clone(&transport))
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn register_vendor_providers(
    builder: PiRuntimeBuilder,
    config: &Config,
    transport: &Arc<dyn HttpTransport>,
    codex_transport_options: CodexTransportOptions,
    codex_credentials: CodexCredentials,
    codex_source: Arc<dyn pi_provider::CredentialSource>,
    xai_source: Arc<dyn pi_provider::CredentialSource>,
    stored_credentials: &BTreeMap<String, StoredCredential>,
    stored_copilot: Option<(String, GitHubCopilotStoredMetadata)>,
    openrouter_catalog: Vec<pi_core::ModelSpec>,
) -> PiRuntimeBuilder {
    let openai_key = selected_api_key(config, "openai")
        .or_else(|| std::env::var("OPENAI_API_KEY").ok())
        .or_else(|| stored_secret(stored_credentials, "openai"));
    let openai_source = builtin_source(config, "openai");
    let builder = builder.try_provider_plugin_factory({
        let transport = Arc::clone(transport);
        move || {
            pi_plugin_openai::OpenAiPlugin::from_stored_with_transport(
                openai_key.clone(),
                Arc::clone(&openai_source),
                Arc::clone(&transport),
            )
        }
    });

    let anthropic_explicit = selected_api_key(config, "anthropic");
    let stored_anthropic = stored_credentials.get("anthropic").cloned();
    let anthropic_source = builtin_source(config, "anthropic");
    let builder = builder.provider_plugin_factory({
        let transport = Arc::clone(transport);
        move || {
            (match &anthropic_explicit {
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
        let transport = Arc::clone(transport);
        builder.provider_plugin_factory(move || {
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

    let builder = if config.provider == "xai" {
        builder
    } else {
        let stored_xai = stored_secret(stored_credentials, "xai");
        let transport = Arc::clone(transport);
        builder.provider_plugin_factory(move || {
            XAiPlugin::from_stored_with_transport(stored_xai.clone(), Arc::clone(&transport))
                .with_credential_source(Arc::clone(&xai_source), Arc::clone(&transport))
        })
    };

    let google_explicit = selected_api_key(config, "google");
    let stored_google = stored_secret(stored_credentials, "google");
    let google_source = builtin_source(config, "google");
    let builder = builder.try_provider_plugin_factory({
        let transport = Arc::clone(transport);
        move || {
            (match &google_explicit {
                Some(api_key) => {
                    GooglePlugin::new_with_transport(Some(api_key.clone()), Arc::clone(&transport))
                }
                None => GooglePlugin::from_stored_with_transport(
                    stored_google.clone(),
                    Arc::clone(&transport),
                ),
            })
            .map(|plugin| {
                plugin.with_credential_source(Arc::clone(&google_source), Arc::clone(&transport))
            })
        }
    });

    let vertex_explicit = selected_api_key(config, "google-vertex");
    let stored_vertex = stored_credentials.get("google-vertex").cloned();
    let vertex_source = StoredCredentialSource::builtin_with_precedence(
        &config.agent_dir,
        "google-vertex",
        selected_api_key(config, "google-vertex"),
        CredentialPrecedence::StoredFirst,
    );
    let builder = builder.try_provider_plugin_factory({
        let transport = Arc::clone(transport);
        move || {
            (match &vertex_explicit {
                Some(api_key) => GoogleVertexPlugin::new_with_transport(
                    Some(api_key.clone()),
                    Arc::clone(&transport),
                ),
                None => GoogleVertexPlugin::from_stored_with_environment_and_transport(
                    stored_vertex
                        .as_ref()
                        .and_then(StoredCredential::secret)
                        .map(str::to_owned),
                    stored_vertex
                        .as_ref()
                        .and_then(StoredCredential::environment)
                        .cloned()
                        .unwrap_or_default(),
                    Arc::clone(&transport),
                ),
            })
            .map(|plugin| {
                plugin.with_ambient_credential_source(
                    Arc::clone(&vertex_source),
                    Arc::clone(&transport),
                )
            })
        }
    });

    let mistral_explicit = selected_api_key(config, "mistral");
    let stored_mistral = stored_secret(stored_credentials, "mistral");
    let mistral_source = builtin_source(config, "mistral");
    let builder = builder.try_provider_plugin_factory({
        let transport = Arc::clone(transport);
        move || {
            (match &mistral_explicit {
                Some(api_key) => {
                    MistralPlugin::new_with_transport(Some(api_key.clone()), Arc::clone(&transport))
                }
                None => MistralPlugin::from_stored_with_transport(
                    stored_mistral.clone(),
                    Arc::clone(&transport),
                ),
            })
            .map(|plugin| {
                plugin.with_credential_source(Arc::clone(&mistral_source), Arc::clone(&transport))
            })
        }
    });

    let azure_explicit = selected_api_key(config, "azure")
        .or_else(|| selected_api_key(config, "azure-openai-responses"));
    let stored_azure = stored_secret(stored_credentials, "azure")
        .or_else(|| stored_secret(stored_credentials, "azure-openai-responses"));
    let azure_source =
        StoredCredentialSource::builtin(&config.agent_dir, "azure", azure_explicit.clone());
    let azure_compatibility_source = StoredCredentialSource::builtin(
        &config.agent_dir,
        "azure-openai-responses",
        selected_api_key(config, "azure-openai-responses")
            .or_else(|| selected_api_key(config, "azure")),
    );
    let builder = builder.try_provider_plugin_factory({
        let transport = Arc::clone(transport);
        move || {
            (match &azure_explicit {
                Some(api_key) => AzureOpenAiPlugin::new_with_transport(
                    Some(api_key.clone()),
                    Arc::clone(&transport),
                ),
                None => AzureOpenAiPlugin::from_stored_with_transport(
                    stored_azure.clone(),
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

    let openrouter_explicit = selected_api_key(config, "openrouter");
    let stored_openrouter = stored_secret(stored_credentials, "openrouter");
    let openrouter_source = builtin_source(config, "openrouter");
    let builder = builder.try_provider_plugin_factory({
        let transport = Arc::clone(transport);
        move || {
            (match &openrouter_explicit {
                Some(api_key) => OpenRouterPlugin::new_with_transport(
                    Some(api_key.clone()),
                    Arc::clone(&transport),
                ),
                None => OpenRouterPlugin::from_stored_with_transport(
                    stored_openrouter.clone(),
                    Arc::clone(&transport),
                ),
            })
            .map(|plugin| {
                plugin
                    .with_catalog(openrouter_catalog.clone())
                    .with_credential_source(Arc::clone(&openrouter_source), Arc::clone(&transport))
            })
        }
    });

    let copilot_explicit = selected_api_key(config, "github-copilot");
    let copilot_source = builtin_source(config, "github-copilot");
    builder.try_provider_plugin_factory({
        let transport = Arc::clone(transport);
        move || {
            (match &copilot_explicit {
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
                plugin.with_credential_source(Arc::clone(&copilot_source), Arc::clone(&transport))
            })
        }
    })
}

fn register_gateway_and_cloud_providers(
    mut builder: PiRuntimeBuilder,
    config: &Config,
    transport: Arc<dyn HttpTransport>,
    stored_credentials: &BTreeMap<String, StoredCredential>,
    radius_catalogs: BTreeMap<String, (String, String, Vec<pi_core::ModelSpec>)>,
) -> PiRuntimeBuilder {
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
        let source: Arc<dyn pi_provider::CredentialSource> = Arc::new(StoredCredentialSource::new(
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
            .or_else(|| stored_secret(stored_credentials, &id));
        let source: Arc<dyn pi_provider::CredentialSource> = Arc::new(StoredCredentialSource::new(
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

    let bedrock_explicit = selected_api_key(config, "amazon-bedrock");
    let stored_bedrock = stored_credentials.get("amazon-bedrock").cloned();
    let bedrock_source = StoredCredentialSource::builtin_with_precedence(
        &config.agent_dir,
        "amazon-bedrock",
        selected_api_key(config, "amazon-bedrock"),
        CredentialPrecedence::StoredFirst,
    );
    builder.try_provider_plugin_factory(move || {
        let token = bedrock_explicit.clone().or_else(|| {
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
        AmazonBedrockPlugin::from_stored_with_transport(token, environment, Arc::clone(&transport))
            .map(|plugin| {
                plugin.with_ambient_credential_source(
                    Arc::clone(&bedrock_source),
                    Arc::clone(&transport),
                )
            })
    })
}

fn initial_radius_catalogs(
    config: &Config,
    stored_credentials: &BTreeMap<String, StoredCredential>,
) -> BTreeMap<String, (String, String, Vec<pi_core::ModelSpec>)> {
    let mut catalogs = BTreeMap::new();
    let default_gateway = pi_plugin_gateways::radius::radius_gateway_url();
    let default_legacy = legacy_radius_gateway_config(stored_credentials, "radius");
    let default_models = pi_plugin_gateways::radius::initial_radius_models(
        &config.agent_dir,
        "radius",
        &default_gateway,
        default_legacy.as_ref(),
    );
    catalogs.insert(
        "radius".to_owned(),
        ("Radius".to_owned(), default_gateway, default_models),
    );
    if let Ok(models_file) = pi_plugin_models::ModelsPlugin::load(
        pi_plugin_models::ModelsPluginOptions::for_agent_dir(&config.agent_dir),
    ) {
        for (id, name, base_url) in models_file.radius_oauth_providers() {
            let gateway = pi_plugin_gateways::radius::gateway_from_base_url(&base_url);
            let legacy = legacy_radius_gateway_config(stored_credentials, id.as_str());
            let initial = pi_plugin_gateways::radius::initial_radius_models(
                &config.agent_dir,
                id.as_str(),
                &gateway,
                legacy.as_ref(),
            );
            catalogs.insert(id.to_string(), (name, gateway, initial));
        }
    }
    catalogs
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

fn configured_transport(settings: &SettingsValues) -> Result<Arc<dyn HttpTransport>, RuntimeError> {
    let transport = ReqwestTransport::with_config(provider_transport_config(settings))
        .map_err(|error| RuntimeError::Build(error.to_string()))?;
    Ok(Arc::new(transport))
}

fn builtin_source(config: &Config, provider: &str) -> Arc<dyn pi_provider::CredentialSource> {
    StoredCredentialSource::builtin(
        &config.agent_dir,
        provider,
        selected_api_key(config, provider),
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

pub(super) fn selected_api_key(config: &Config, provider: &str) -> Option<String> {
    (config.provider == provider)
        .then(|| config.api_key.clone())
        .flatten()
}
