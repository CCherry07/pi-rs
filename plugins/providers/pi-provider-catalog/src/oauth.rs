//! Canonical provider environment-variable mapping and built-in OAuth token refresh.

use std::collections::BTreeMap;
use std::sync::Arc;

use pi_provider::{
    AuthCredentialSource, CredentialKind, CredentialPrecedence, CredentialRepository, EnvLookup,
    OAuthRefresher, StoredCredential,
};

pub fn provider_environment_variables(
    provider: &str,
    include_openai_compatible: bool,
    is_radius: bool,
) -> Vec<(String, CredentialKind)> {
    use CredentialKind::{ApiKey, Bearer, OAuth};

    let builtins: &[(&str, CredentialKind)] = match provider {
        "anthropic" => &[
            ("ANTHROPIC_AUTH_TOKEN", Bearer),
            ("ANTHROPIC_OAUTH_TOKEN", OAuth),
            ("ANTHROPIC_API_KEY", ApiKey),
        ],
        "xai" => &[("XAI_API_KEY", ApiKey)],
        "openai" => &[("OPENAI_API_KEY", ApiKey)],
        "openai-compatible" if include_openai_compatible => &[("OPENAI_API_KEY", ApiKey)],
        "github-copilot" => &[("COPILOT_GITHUB_TOKEN", ApiKey)],
        "kimi-coding" => &[("KIMI_API_KEY", ApiKey)],
        "google" => &[("GEMINI_API_KEY", ApiKey)],
        "google-vertex" => &[("GOOGLE_CLOUD_API_KEY", ApiKey)],
        "mistral" => &[("MISTRAL_API_KEY", ApiKey)],
        "azure" | "azure-openai-responses" => &[("AZURE_OPENAI_API_KEY", ApiKey)],
        "openrouter" => &[("OPENROUTER_API_KEY", ApiKey)],
        "amazon-bedrock" => &[("AWS_BEARER_TOKEN_BEDROCK", Bearer)],
        "radius" => &[("RADIUS_API_KEY", ApiKey)],
        _ => &[],
    };
    if !builtins.is_empty() {
        return builtins
            .iter()
            .map(|(key, kind)| ((*key).to_owned(), kind.clone()))
            .collect();
    }
    if let Some(definition) = pi_plugin_gateways::gateway_definitions()
        .iter()
        .find(|definition| definition.id == provider)
    {
        return definition
            .environment
            .iter()
            .map(|key| (key.clone(), ApiKey))
            .collect();
    }
    if is_radius {
        return vec![("RADIUS_API_KEY".to_owned(), ApiKey)];
    }
    Vec::new()
}

pub fn read_environment_credential(
    provider: &str,
    is_radius: bool,
    env_lookup: Option<&EnvLookup>,
) -> Option<(String, &'static str)> {
    let lookup = env_lookup?;
    provider_environment_variables(provider, true, is_radius)
        .into_iter()
        .find_map(|(name, kind)| {
            lookup(&name).map(|value| {
                (
                    value,
                    match kind {
                        CredentialKind::OAuth => "oauth",
                        CredentialKind::ApiKey | CredentialKind::Bearer => "api_key",
                    },
                )
            })
        })
}

#[derive(Clone, Debug, Default)]
pub struct BuiltinOAuthRefresher {
    radius_gateways: BTreeMap<String, String>,
    env_lookup: Option<usize>,
    default_radius_gateway: Option<String>,
}

impl BuiltinOAuthRefresher {
    pub fn new(
        radius_gateways: BTreeMap<String, String>,
        default_radius_gateway: Option<String>,
    ) -> Self {
        Self {
            radius_gateways,
            env_lookup: None,
            default_radius_gateway,
        }
    }
}

#[async_trait::async_trait]
impl OAuthRefresher for BuiltinOAuthRefresher {
    async fn refresh(
        &self,
        _repository: &dyn CredentialRepository,
        provider: &str,
        credential: StoredCredential,
    ) -> Result<StoredCredential, String> {
        let _ = self.env_lookup;
        let StoredCredential::Oauth {
            refresh, mut extra, ..
        } = credential
        else {
            return Ok(credential);
        };
        if refresh.trim().is_empty() {
            return Err(format!(
                "stored {provider} OAuth token expired; run `pi auth login {provider} --oauth`"
            ));
        }
        let radius_gateway = if provider == "radius"
            || extra
                .get("oauthProvider")
                .and_then(serde_json::Value::as_str)
                == Some("radius")
        {
            self.radius_gateways
                .get(provider)
                .cloned()
                .or_else(|| {
                    extra
                        .get("gatewayUrl")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .or_else(|| {
                    (provider == "radius").then(|| {
                        self.default_radius_gateway.clone().unwrap_or_else(|| {
                            pi_plugin_gateways::radius::DEFAULT_RADIUS_GATEWAY.to_owned()
                        })
                    })
                })
        } else {
            self.radius_gateways.get(provider).cloned()
        };
        let (access, refresh, expires) = match provider {
            "openai" => {
                let value = pi_plugin_openai::chatgpt_oauth::refresh(
                    &refresh,
                    extra
                        .get("clientId")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(""),
                )
                .await?;
                extra.extend(value.metadata);
                (value.access, value.refresh, value.expires)
            }
            "kimi-coding" => {
                let value = pi_plugin_gateways::kimi_oauth::refresh(&refresh).await?;
                (value.access, value.refresh, value.expires)
            }
            "meta" => {
                let value = pi_plugin_gateways::meta_oauth::refresh(&refresh).await?;
                (value.access, value.refresh, value.expires)
            }
            "anthropic" => {
                let value = pi_plugin_anthropic::refresh(&refresh).await?;
                (value.access, value.refresh, value.expires)
            }
            "xai" => {
                let value = pi_plugin_xai::refresh(&refresh).await?;
                (value.access, value.refresh, value.expires)
            }
            "openai-codex" => {
                let value = pi_plugin_openai::refresh_openai_oauth(&refresh).await?;
                (value.access, value.refresh, value.expires)
            }
            "github-copilot" => {
                let value = pi_plugin_copilot::refresh_github_copilot_oauth(
                    &refresh,
                    extra
                        .get("enterpriseUrl")
                        .and_then(serde_json::Value::as_str),
                )
                .await?;
                extra.insert(
                    "availableModelIds".into(),
                    serde_json::json!(value.available_model_ids),
                );
                (value.access, value.refresh, value.expires)
            }
            _ if radius_gateway.is_some() => {
                let gateway = radius_gateway.expect("checked Some");
                let value = pi_plugin_gateways::radius::oauth::refresh(&gateway, &refresh).await?;
                if let Some(scope) = value.scope {
                    extra.insert("scope".into(), serde_json::Value::String(scope));
                }
                (value.access, value.refresh, value.expires)
            }
            _ => {
                return Err(format!(
                    "provider {provider} does not support OAuth refresh"
                ));
            }
        };
        Ok(StoredCredential::Oauth {
            access,
            refresh,
            expires: expires as f64,
            extra,
        })
    }
}

pub fn builtin_credential_source(
    credentials: Arc<dyn CredentialRepository>,
    radius_gateways: &BTreeMap<String, String>,
    env_lookup: Option<EnvLookup>,
    provider: &str,
    explicit: Option<String>,
) -> Arc<dyn pi_provider::CredentialSource> {
    builtin_credential_source_with_precedence(
        credentials,
        radius_gateways,
        env_lookup,
        provider,
        explicit,
        CredentialPrecedence::EnvironmentFirst,
    )
}

pub fn builtin_credential_source_with_precedence(
    credentials: Arc<dyn CredentialRepository>,
    radius_gateways: &BTreeMap<String, String>,
    env_lookup: Option<EnvLookup>,
    provider: &str,
    explicit: Option<String>,
    precedence: CredentialPrecedence,
) -> Arc<dyn pi_provider::CredentialSource> {
    let is_radius = radius_gateways.contains_key(provider);
    let environment = provider_environment_variables(provider, false, is_radius);
    let default_radius_gateway = env_lookup
        .as_ref()
        .and_then(|lookup| lookup(pi_plugin_gateways::radius::ENV_RADIUS_GATEWAY))
        .map(|url| pi_plugin_gateways::radius::normalize_radius_gateway_url(&url));
    let refresher = Arc::new(BuiltinOAuthRefresher::new(
        radius_gateways.clone(),
        default_radius_gateway,
    ));
    Arc::new(
        AuthCredentialSource::new(credentials, provider)
            .with_explicit_key(explicit)
            .with_environment(environment, env_lookup)
            .with_precedence(precedence)
            .with_refresher(refresher),
    )
}
