//! Programmable credential adapter and baseline snapshots for MCP sessions.

use std::collections::BTreeMap;
use std::sync::Arc;

use pi_plugin_mcp::{McpClientAuth, McpOAuthCredentialStore, McpProviderTokenResolver};
use pi_provider::{CredentialPrecedence, CredentialRepository, EnvLookup};
use pi_provider_catalog::builtin_credential_source_with_precedence;

pub type RadiusGatewayLookup = Arc<dyn Fn() -> BTreeMap<String, String> + Send + Sync>;

/// Builds an [`McpClientAuth`] backed by pure credential and OAuth stores without local files.
pub fn programmatic_mcp_client_auth(credentials: Arc<dyn CredentialRepository>) -> McpClientAuth {
    build_mcp_client_auth(
        credentials,
        McpOAuthCredentialStore::memory(),
        Arc::new(BTreeMap::new),
        None,
    )
}

/// Builds an [`McpClientAuth`] over caller-supplied [`CredentialRepository`],
/// [`McpOAuthCredentialStore`], optional Radius gateway table, and optional [`EnvLookup`].
pub fn build_mcp_client_auth(
    credentials: Arc<dyn CredentialRepository>,
    oauth_store: McpOAuthCredentialStore,
    radius_gateways: RadiusGatewayLookup,
    env_lookup: Option<EnvLookup>,
) -> McpClientAuth {
    McpClientAuth::default()
        .with_oauth_store(oauth_store)
        .with_provider_tokens(Arc::new(RepositoryProviderTokens {
            credentials,
            radius_gateways,
            env_lookup,
        }))
}

#[derive(PartialEq, Eq)]
struct CredentialRevision {
    oauth: [u8; 32],
    providers: BTreeMap<String, [u8; 32]>,
}

/// Credential baselines are captured before preparing any transports. The sole strong MCP
/// generation lease is moved into the existing non-executable freshness object, not a plugin.
pub struct McpCredentialSnapshot {
    credentials: Arc<dyn CredentialRepository>,
    watch: pi_plugin_mcp::McpCredentialWatch,
    baseline: CredentialRevision,
}

impl McpCredentialSnapshot {
    pub fn capture(
        credentials: Arc<dyn CredentialRepository>,
        watch: pi_plugin_mcp::McpCredentialWatch,
    ) -> Self {
        let baseline = credential_revision(credentials.as_ref(), &watch);
        Self {
            credentials,
            watch,
            baseline,
        }
    }

    pub fn provider_revisions(&self) -> BTreeMap<String, [u8; 32]> {
        self.baseline.providers.clone()
    }

    pub fn with_readiness(
        self,
        readiness: pi_plugin_mcp::McpGenerationReadiness,
    ) -> Arc<dyn pi_session::GenerationFreshness> {
        Arc::new(move || {
            Ok(readiness.changed()
                || credential_revision(self.credentials.as_ref(), &self.watch) != self.baseline)
        })
    }
}

fn credential_revision(
    credentials: &dyn CredentialRepository,
    watch: &pi_plugin_mcp::McpCredentialWatch,
) -> CredentialRevision {
    CredentialRevision {
        oauth: opaque_revision(watch.oauth_revision()),
        providers: watch
            .provider_names()
            .iter()
            .map(|provider| {
                (
                    provider.clone(),
                    opaque_revision(credentials.read(provider)),
                )
            })
            .collect(),
    }
}

fn opaque_revision<T: serde::Serialize, E>(value: Result<T, E>) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let bytes = match value {
        Ok(value) => serde_json::to_vec(&(true, value)),
        Err(_) => serde_json::to_vec(&(false, ())),
    }
    .unwrap_or_else(|_| b"unavailable credential revision".to_vec());
    Sha256::digest(bytes).into()
}

struct RepositoryProviderTokens {
    credentials: Arc<dyn CredentialRepository>,
    radius_gateways: RadiusGatewayLookup,
    env_lookup: Option<EnvLookup>,
}

#[async_trait::async_trait]
impl McpProviderTokenResolver for RepositoryProviderTokens {
    async fn token(&self, provider: &str) -> Result<Option<String>, String> {
        let gateways = (self.radius_gateways)();
        let source = builtin_credential_source_with_precedence(
            self.credentials.clone(),
            &gateways,
            self.env_lookup.clone(),
            provider,
            None,
            CredentialPrecedence::StoredFirst,
        );
        let (_, signal) = pi_core::AbortHandle::new();
        source
            .resolve(&signal)
            .await
            .map(|credential| {
                credential
                    .map(|credential| credential.secret)
                    .filter(|secret| !secret.trim().is_empty())
            })
            .map_err(|_| "Provider credentials could not be resolved; use pi auth login".into())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use pi_provider::{CredentialStore, StoredCredential};

    use super::*;

    #[tokio::test]
    async fn provider_tokens_reread_repository_updates_without_a_generation() {
        let store = CredentialStore::new();
        let resolver = RepositoryProviderTokens {
            credentials: store.clone().into_repository(),
            radius_gateways: Arc::new(BTreeMap::new),
            env_lookup: None,
        };
        assert_eq!(resolver.token("fixture-provider").await.unwrap(), None);
        for key in ["first-fixture-key", "replacement-fixture-key"] {
            store.insert("fixture-provider", StoredCredential::api_key(key));
            assert_eq!(
                resolver.token("fixture-provider").await.unwrap().as_deref(),
                Some(key)
            );
        }
        store.clear();
        assert_eq!(resolver.token("fixture-provider").await.unwrap(), None);
    }

    #[tokio::test]
    async fn expired_oauth_uses_shared_refresh_policy_and_redacts_failure() {
        let store = CredentialStore::new().with_credential(
            "fixture-provider",
            StoredCredential::Oauth {
                access: "must-not-return-expired-token".into(),
                refresh: "must-not-log-refresh-token".into(),
                expires: 0.0,
                extra: BTreeMap::new(),
            },
        );
        let resolver = RepositoryProviderTokens {
            credentials: store.into_repository(),
            radius_gateways: Arc::new(BTreeMap::new),
            env_lookup: None,
        };
        assert_eq!(
            resolver.token("fixture-provider").await.unwrap_err(),
            "Provider credentials could not be resolved; use pi auth login"
        );
    }
}
