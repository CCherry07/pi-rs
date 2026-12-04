//! Canonical provider environment-variable mapping and API-key expansion.

use std::path::Path;

use pi_provider::CredentialKind;

pub(super) fn provider_environment_variables(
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

pub(super) fn read_environment_credential(
    provider: &str,
    is_radius: bool,
) -> Option<(String, &'static str)> {
    provider_environment_variables(provider, true, is_radius)
        .into_iter()
        .find_map(|(name, kind)| {
            std::env::var(&name)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .map(|value| {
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

pub(super) fn configured_radius_gateway(agent_dir: &Path, provider: &str) -> Option<String> {
    let models = pi_plugin_models::ModelsPlugin::load(
        pi_plugin_models::ModelsPluginOptions::for_agent_dir(agent_dir),
    )
    .ok()?;
    models
        .radius_oauth_providers()
        .into_iter()
        .find(|(id, _, _)| id.as_str() == provider)
        .map(|(_, _, base_url)| pi_plugin_gateways::radius::gateway_from_base_url(&base_url))
}

pub(super) fn resolve_configured_api_key(configured: &str) -> Option<String> {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = std::env::var(trimmed)
        && !value.trim().is_empty()
    {
        return Some(value);
    }
    if let Some(rest) = trimmed.strip_prefix('$') {
        let name = rest
            .strip_prefix('{')
            .and_then(|inner| inner.strip_suffix('}'))
            .unwrap_or(rest);
        return std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty());
    }
    if trimmed.starts_with('!') {
        return None;
    }
    Some(trimmed.to_string())
}
