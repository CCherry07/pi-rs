//! Account-scoped catalog refresh for OpenRouter and Radius OAuth gateways.

use std::collections::BTreeMap;

use pi_settings::SettingsValues;

use crate::Config;
use crate::auth::{StoredCredential, StoredCredentialSource};

use super::BuiltinProviderSet;
use super::builtin::selected_api_key;

impl BuiltinProviderSet {
    pub(super) async fn refresh_radius_catalogs(
        &mut self,
        config: &Config,
        settings: &SettingsValues,
    ) -> Vec<String> {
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
                    proxy: settings.http_proxy.as_deref(),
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

    pub(super) async fn refresh_openrouter(
        &mut self,
        config: &Config,
        settings: &SettingsValues,
    ) -> Result<(), String> {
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
            settings.http_proxy.as_deref(),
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
