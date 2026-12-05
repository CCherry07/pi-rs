//! JavaScript extension OAuth credential adapters and runtime provider auth queries.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use pi::provider::{
    AuthCredentialSource, CredentialKind, CredentialSource, ProviderCredential, StoredCredential,
    process_env_lookup, raw_metadata, resolve_configured_api_key,
};
use pi::providers::catalog::builtin_credential_source;
use pi::session::PluginProviderAuthAccess;
use pi_js_plugin::{
    JsProviderCallbackClient, JsProviderCredentialResolver, JsProviderOAuthManifest,
};

use super::file_store::{FileCredentialRepository, read_stored_credential};
use crate::host::disk_bridge::configured_radius_gateways_on_disk;

pub(crate) struct JsOAuthCredentialSource {
    pub(crate) agent_dir: PathBuf,
    pub(crate) provider: String,
    pub(crate) client: JsProviderCallbackClient,
    pub(crate) oauth: JsProviderOAuthManifest,
}

impl JsOAuthCredentialSource {
    async fn resolve_credential_with_secret(
        &self,
        signal: &pi_core::AbortSignal,
    ) -> Result<Option<ProviderCredential>, pi_plugin::ProviderError> {
        let client = self.client.clone();
        let refresh_callback_id = self.oauth.refresh_token_callback_id.clone();
        let provider = self.provider.clone();
        let stored = AuthCredentialSource::new(
            FileCredentialRepository::new(&self.agent_dir),
            &self.provider,
        )
        .resolve_stored_with(signal, move |credential| async move {
            let Some(callback_id) = refresh_callback_id else {
                return Err(format!(
                    "stored {provider} OAuth token expired and no oauth.refreshToken callback is registered"
                ));
            };
            let refreshed = client
                .invoke_oauth_refresh(&callback_id, oauth_to_json(&credential))
                .await
                .map_err(|error| error.message)?;
            oauth_from_json(refreshed, &provider)
        })
        .await
        .map_err(pi_plugin::ProviderError::Failure)?;

        let Some(cred @ StoredCredential::Oauth { .. }) = stored else {
            return Ok(None);
        };
        let extra = match &cred {
            StoredCredential::Oauth { extra, .. } => extra.clone(),
            StoredCredential::ApiKey { .. } => Default::default(),
        };
        let secret = if let Some(callback_id) = &self.oauth.get_api_key_callback_id {
            self.client
                .invoke_oauth_get_api_key(callback_id, oauth_to_json(&cred))
                .await
                .map_err(|error| pi_plugin::ProviderError::Failure(error.message))?
        } else {
            cred.secret().unwrap_or_default().to_string()
        };
        if secret.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(ProviderCredential {
            secret,
            kind: CredentialKind::OAuth,
            metadata: raw_metadata(&extra),
        }))
    }
}

#[async_trait]
impl CredentialSource for JsOAuthCredentialSource {
    async fn check(
        &self,
        signal: &pi_core::AbortSignal,
    ) -> Result<Option<ProviderCredential>, pi_plugin::ProviderError> {
        if signal.is_aborted() {
            return Err(pi_plugin::ProviderError::Aborted);
        }
        let stored = read_stored_credential(&self.agent_dir, &self.provider)
            .map_err(pi_plugin::ProviderError::Failure)?;
        Ok(stored.and_then(|value| match value {
            StoredCredential::Oauth { access, extra, .. } if !access.trim().is_empty() => {
                Some(ProviderCredential {
                    secret: access,
                    kind: CredentialKind::OAuth,
                    metadata: raw_metadata(&extra),
                })
            }
            _ => None,
        }))
    }

    async fn resolve(
        &self,
        signal: &pi_core::AbortSignal,
    ) -> Result<Option<ProviderCredential>, pi_plugin::ProviderError> {
        self.resolve_credential_with_secret(signal).await
    }
}

#[async_trait]
impl JsProviderCredentialResolver for JsOAuthCredentialSource {
    async fn resolve_api_key(
        &self,
        signal: &pi_core::AbortSignal,
    ) -> Result<Option<String>, pi_plugin::ProviderError> {
        Ok(self
            .resolve_credential_with_secret(signal)
            .await?
            .map(|cred| cred.secret))
    }

    async fn is_available(
        &self,
        signal: &pi_core::AbortSignal,
    ) -> Result<bool, pi_plugin::ProviderError> {
        Ok(CredentialSource::check(self, signal).await?.is_some())
    }
}

pub(crate) struct CodingProviderAuthAccess {
    pub(crate) agent_dir: PathBuf,
    pub(crate) oauth_sources: BTreeMap<pi_core::ProviderId, Arc<JsOAuthCredentialSource>>,
    pub(crate) explicit_api_keys: BTreeMap<pi_core::ProviderId, String>,
}

#[async_trait]
impl PluginProviderAuthAccess for CodingProviderAuthAccess {
    fn is_using_oauth(&self, provider: &pi_core::ProviderId) -> Result<bool, String> {
        Ok(read_stored_credential(&self.agent_dir, provider.as_str())?
            .is_some_and(|cred| cred.is_oauth() && cred.secret().is_some()))
    }

    async fn api_key_for_provider(
        &self,
        provider: &pi_core::ProviderId,
    ) -> Result<Option<String>, String> {
        let (_abort, signal) = pi_core::AbortHandle::new();
        if let Some(source) = self.oauth_sources.get(provider) {
            return match CredentialSource::resolve(source.as_ref(), &signal).await {
                Ok(Some(cred)) if !cred.secret.trim().is_empty() => Ok(Some(cred.secret)),
                Ok(_) => Ok(None),
                Err(error) => Err(error.to_string()),
            };
        }
        if let Some(configured) = self.explicit_api_keys.get(provider)
            && let Some(resolved) = resolve_configured_api_key(configured)
        {
            return Ok(Some(resolved));
        }
        let gateways = configured_radius_gateways_on_disk(&self.agent_dir);
        let builtin = builtin_credential_source(
            FileCredentialRepository::new(&self.agent_dir),
            &gateways,
            Some(process_env_lookup()),
            provider.as_str(),
            None,
        );
        match builtin.resolve(&signal).await {
            Ok(Some(cred)) if !cred.secret.trim().is_empty() => Ok(Some(cred.secret)),
            Ok(_) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }
}

fn oauth_to_json(credential: &StoredCredential) -> serde_json::Value {
    match credential {
        StoredCredential::Oauth {
            access,
            refresh,
            expires,
            extra,
        } => {
            let mut map = serde_json::Map::new();
            for (key, value) in extra {
                map.insert(key.clone(), value.clone());
            }
            map.insert("access".into(), serde_json::json!(access));
            map.insert("refresh".into(), serde_json::json!(refresh));
            map.insert("expires".into(), serde_json::json!(expires));
            serde_json::Value::Object(map)
        }
        StoredCredential::ApiKey { .. } => serde_json::Value::Null,
    }
}

fn oauth_from_json(value: serde_json::Value, provider: &str) -> Result<StoredCredential, String> {
    let mut obj = value
        .as_object()
        .ok_or_else(|| format!("{provider} oauth.refreshToken must return an object"))?
        .clone();
    obj.remove("type");
    let access = obj
        .remove("access")
        .and_then(|v| v.as_str().map(str::to_string))
        .ok_or_else(|| format!("{provider} oauth.refreshToken missing access token"))?;
    let refresh = obj
        .remove("refresh")
        .and_then(|v| v.as_str().map(str::to_string))
        .ok_or_else(|| format!("{provider} oauth.refreshToken missing refresh token"))?;
    let expires = obj
        .remove("expires")
        .and_then(|v| v.as_f64())
        .ok_or_else(|| format!("{provider} oauth.refreshToken missing expires timestamp"))?;
    let extra = obj.into_iter().collect();
    Ok(StoredCredential::Oauth {
        access,
        refresh,
        expires,
        extra,
    })
}
