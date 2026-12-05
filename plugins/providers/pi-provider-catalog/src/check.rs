//! Credential readiness without project discovery, sessions, or model requests.

use std::path::PathBuf;
use std::sync::Arc;

use pi_core::{AbortHandle, ModelId, ProviderId};
use pi_plugin_models::ModelsPlugin;
use pi_provider::AuthCredentialSource;
use pi_runtime::PiRuntime;
use pi_session::InitialModelRequest;
use serde::Serialize;

use super::BuiltinProviderSet;
use super::config::ProviderCatalogConfig;
use super::oauth::{BuiltinOAuthRefresher, read_environment_credential};

#[derive(Clone, Debug, Default)]
pub struct AuthCheckOptions {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub credentials: bool,
    pub no_refresh: bool,
}

#[derive(Clone, Debug)]
pub struct AuthCheckDefaults {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub fallback_model: String,
    pub cwd: PathBuf,
}

impl Default for AuthCheckDefaults {
    fn default() -> Self {
        Self {
            default_provider: None,
            default_model: None,
            fallback_model: "gpt-5-mini".to_owned(),
            cwd: PathBuf::from("."),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthCheckStatus {
    Ready,
    NotReady,
    Invalid,
}

impl AuthCheckStatus {
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Ready => 0,
            Self::NotReady => 1,
            Self::Invalid => 2,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::NotReady => "not_ready",
            Self::Invalid => "invalid",
        }
    }
}

/// May contain a credential only when explicitly requested; deliberately no Debug.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthCheckResult {
    pub status: AuthCheckStatus,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credentials: Option<String>,
}

impl AuthCheckResult {
    fn state(provider: String, status: AuthCheckStatus, reason: Option<&'static str>) -> Self {
        Self {
            status,
            provider,
            reason,
            auth_type: None,
            credentials: None,
        }
    }
}

/// Resolves configured credentials against a [`ProviderCatalogConfig`]
/// and optionally refreshes OAuth without materializing a session.
pub async fn check_provider_auth(
    config: &ProviderCatalogConfig,
    defaults: &AuthCheckDefaults,
    options: &AuthCheckOptions,
) -> AuthCheckResult {
    let requested = options
        .provider
        .as_deref()
        .or(options.model.as_deref())
        .or(defaults.default_provider.as_deref())
        .unwrap_or(&config.primary_provider)
        .to_owned();
    let mut selected = requested;
    match check_inner(config, defaults, options, &mut selected).await {
        Ok(result) => result,
        Err(()) => {
            AuthCheckResult::state(selected, AuthCheckStatus::Invalid, Some("invalid_state"))
        }
    }
}

async fn check_inner(
    config: &ProviderCatalogConfig,
    defaults: &AuthCheckDefaults,
    options: &AuthCheckOptions,
    selected: &mut String,
) -> Result<AuthCheckResult, ()> {
    if config.models_read_error.is_some() {
        return Err(());
    }
    let builtins = BuiltinProviderSet::prepare(config).map_err(|_| ())?;
    let radius_gateways = builtins.radius_gateway_map();
    let models = ModelsPlugin::load(builtins.model_options(config)).map_err(|_| ())?;
    let runtime = builtins
        .register_runtime(PiRuntime::builder(), config)
        .provider_plugin(models.clone())
        .agent_options(pi_agent::AgentOptions {
            provider_id: ProviderId::new(&config.primary_provider),
            model_id: ModelId::new(&defaults.fallback_model),
            cwd: defaults.cwd.clone(),
            ..Default::default()
        })
        .build()
        .map_err(|_| ())?;
    let provider = select_provider(config, defaults, options, &runtime)?;
    *selected = provider.to_string();
    if !runtime.has_provider(&provider) {
        return Ok(AuthCheckResult::state(
            selected.clone(),
            AuthCheckStatus::NotReady,
            Some("provider_not_found"),
        ));
    }
    let (_, signal) = AbortHandle::new();
    let route = models
        .catalog_request_config(&provider, &signal)
        .await
        .map_err(|_| ())?;
    let mut auth_type = if provider.as_str() == "openai-codex" {
        "oauth"
    } else {
        "api_key"
    };
    let mut credential = route.api_key.filter(|key| !key.trim().is_empty());
    if credential.is_none() {
        credential = route.headers.iter().find_map(|(name, value)| {
            name.eq_ignore_ascii_case("authorization")
                .then(|| value.split_once(' '))
                .flatten()
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                .map(|(_, value)| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        });
    }
    if credential.is_none() {
        credential = config.selected_api_key(provider.as_str());
    }
    let is_radius = provider.as_str() == "radius"
        || models
            .radius_oauth_providers()
            .iter()
            .any(|(id, _, _)| id == &provider);
    if credential.is_none()
        && let Some((secret, kind)) =
            read_environment_credential(provider.as_str(), is_radius, config.env_lookup.as_ref())
    {
        credential = Some(secret);
        auth_type = kind;
    }
    if credential.is_none() {
        let default_radius_gateway = config
            .lookup_env(pi_plugin_gateways::radius::ENV_RADIUS_GATEWAY)
            .map(|url| pi_plugin_gateways::radius::normalize_radius_gateway_url(&url));
        let refresher = Arc::new(BuiltinOAuthRefresher::new(
            radius_gateways,
            default_radius_gateway,
        ));
        let stored = if options.no_refresh {
            config.credentials.read(provider.as_str()).map_err(|_| ())?
        } else {
            AuthCredentialSource::new(config.credentials.clone(), provider.as_str())
                .with_refresher(refresher)
                .resolve_stored(&signal)
                .await
                .map_err(|_| ())?
        };
        if let Some(stored) = stored {
            auth_type = stored.kind();
            credential = stored.secret().map(str::to_owned);
        }
    }
    if !runtime.provider_is_available(&provider)
        && (credential.is_none()
            || matches!(
                provider.as_str(),
                "cloudflare-workers-ai" | "cloudflare-ai-gateway"
            ))
    {
        return Ok(AuthCheckResult::state(
            selected.clone(),
            AuthCheckStatus::NotReady,
            Some("credentials_not_configured"),
        ));
    }
    if options.credentials && credential.is_none() {
        return Ok(AuthCheckResult::state(
            selected.clone(),
            AuthCheckStatus::NotReady,
            Some("credential_not_available"),
        ));
    }
    Ok(AuthCheckResult {
        status: AuthCheckStatus::Ready,
        provider: selected.clone(),
        reason: None,
        auth_type: Some(auth_type),
        credentials: options.credentials.then_some(credential).flatten(),
    })
}

fn select_provider(
    config: &ProviderCatalogConfig,
    defaults: &AuthCheckDefaults,
    options: &AuthCheckOptions,
    runtime: &PiRuntime,
) -> Result<ProviderId, ()> {
    let provider = options
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if options.provider.is_some() && provider.is_none() {
        return Err(());
    }
    if let Some(model) = options.model.as_deref() {
        let current = ProviderId::new(provider.unwrap_or(&config.primary_provider));
        let model = runtime
            .resolve_model_reference(&current, model.trim())
            .ok_or(())?;
        if provider.is_some_and(|provider| model.provider.as_str() != provider) {
            return Err(());
        }
        return Ok(model.provider);
    }
    if let Some(provider) = provider {
        return Ok(ProviderId::new(provider));
    }
    if let Some(model) = defaults.default_model.as_deref() {
        let current = ProviderId::new(
            defaults
                .default_provider
                .as_deref()
                .unwrap_or(&config.primary_provider),
        );
        return runtime
            .resolve_model_reference(&current, model)
            .map(|model| model.provider)
            .ok_or(());
    }
    if let Some(provider) = defaults.default_provider.as_deref() {
        return Ok(ProviderId::new(provider));
    }
    InitialModelRequest {
        settings_provider: defaults.default_provider.clone().map(ProviderId::new),
        settings_model: defaults.default_model.clone(),
        ..InitialModelRequest::default()
    }
    .select(runtime)
    .map_err(|_| ())?;
    Ok(runtime.agent().state().provider_id)
}
