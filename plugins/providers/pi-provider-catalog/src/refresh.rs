//! Account-scoped catalog refresh for OpenRouter and Radius OAuth gateways (pure HTTP, zero disk).

use std::collections::BTreeMap;
use std::sync::Arc;

use pi_provider::{AuthCredentialSource, StoredCredential};

use super::BuiltinProviderSet;
use super::config::ProviderCatalogConfig;
use super::oauth::BuiltinOAuthRefresher;

impl BuiltinProviderSet {
    pub(super) async fn refresh_radius_catalogs(
        &mut self,
        config: &ProviderCatalogConfig,
    ) -> Vec<String> {
        use pi_provider::CredentialSource;

        let offline = config.is_effectively_offline();
        let models = self
            .models_snapshot
            .as_ref()
            .expect("catalog refresh follows model snapshot preparation")
            .clone();
        for (id, name, base_url) in models.radius_oauth_providers() {
            let gateway = pi_plugin_gateways::radius::gateway_from_base_url(&base_url);
            let legacy = legacy_radius_gateway_config(&self.stored_credentials, id.as_str());
            let initial = pi_plugin_gateways::radius::resolve_radius_models(
                id.as_str(),
                &gateway,
                config.radius_cached_models.get(id.as_str()).cloned(),
                legacy.as_ref(),
            );
            self.radius_catalogs
                .insert(id.to_string(), (name, gateway, initial));
        }

        let radius_gateways = self.radius_gateway_map();
        let default_radius_gateway = config
            .lookup_env(pi_plugin_gateways::radius::ENV_RADIUS_GATEWAY)
            .map(|url| pi_plugin_gateways::radius::normalize_radius_gateway_url(&url));
        let refresher = Arc::new(BuiltinOAuthRefresher::new(
            radius_gateways,
            default_radius_gateway,
        ));
        let (_, signal) = pi_core::AbortHandle::new();
        let mut warnings = Vec::new();
        let entries = self
            .radius_catalogs
            .iter()
            .map(|(id, (name, gateway, fallback))| {
                (id.clone(), name.clone(), gateway.clone(), fallback.clone())
            })
            .collect::<Vec<_>>();
        for (id, name, gateway, fallback) in entries {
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
                None => match AuthCredentialSource::new(config.credentials.clone(), &id)
                    .with_explicit_key(config.selected_api_key(&id))
                    .with_environment(
                        vec![("RADIUS_API_KEY".into(), pi_provider::CredentialKind::ApiKey)],
                        config.env_lookup.clone(),
                    )
                    .with_refresher(refresher.clone())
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
            match pi_plugin_gateways::radius::fetch_radius_catalog_models(
                &id,
                &gateway,
                key.as_deref(),
                &route.headers,
                config.http_proxy.as_deref(),
                offline,
                fallback,
            )
            .await
            {
                Ok((models, did_refresh)) => {
                    if did_refresh {
                        self.refreshed_radius.insert(id.clone(), models.clone());
                    }
                    self.radius_catalogs.insert(id, (name, gateway, models));
                }
                Err(error) => warnings.push(error),
            }
        }
        warnings
    }

    pub(super) async fn refresh_openrouter(
        &mut self,
        config: &ProviderCatalogConfig,
    ) -> Result<(), String> {
        use pi_provider::CredentialSource;
        if config.is_effectively_offline() {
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
        let refresher = Arc::new(BuiltinOAuthRefresher::new(self.radius_gateway_map(), None));
        let key = match route.api_key {
            Some(key) => Some(key),
            None => AuthCredentialSource::new(config.credentials.clone(), "openrouter")
                .with_explicit_key(config.selected_api_key("openrouter"))
                .with_environment(
                    vec![(
                        "OPENROUTER_API_KEY".into(),
                        pi_provider::CredentialKind::ApiKey,
                    )],
                    config.env_lookup.clone(),
                )
                .with_refresher(refresher)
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
            config.http_proxy.as_deref(),
            self.openrouter_catalog.clone(),
        )
        .await?;
        Ok(())
    }
}

pub(super) fn legacy_radius_gateway_config(
    stored: &BTreeMap<String, StoredCredential>,
    provider: &str,
) -> Option<serde_json::Value> {
    let (StoredCredential::ApiKey { extra, .. } | StoredCredential::Oauth { extra, .. }) =
        stored.get(provider)?;
    extra.get("gatewayConfig").cloned()
}
