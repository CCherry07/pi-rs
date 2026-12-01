use std::sync::Arc;

use async_trait::async_trait;

use crate::auth::{McpProviderTokenResolver, refresh::OAuthTransportOpening};
use crate::peer::McpPeerError;

#[derive(Clone)]
pub(crate) struct AuthAcquisition {
    token: Option<String>,
    oauth: Option<OAuthTransportOpening>,
}

impl AuthAcquisition {
    pub(crate) fn plain(token: Option<String>) -> Self {
        Self { token, oauth: None }
    }

    pub(crate) fn token(&self) -> Option<&String> {
        self.token.as_ref()
    }
}

#[async_trait]
pub(crate) trait HttpAuth: Send + Sync + 'static {
    fn rejection_requires_sign_in(&self, _insufficient_scope: bool) -> bool {
        false
    }

    async fn token(&self) -> Result<Option<String>, McpPeerError> {
        Ok(None)
    }

    async fn refresh(&self) -> Result<bool, McpPeerError> {
        Ok(false)
    }

    async fn acquire(&self) -> Result<AuthAcquisition, McpPeerError> {
        self.token().await.map(AuthAcquisition::plain)
    }

    async fn react(&self, _acquisition: &AuthAcquisition) -> Result<bool, McpPeerError> {
        self.refresh().await
    }

    async fn settle(&self) {}
}

pub(crate) struct AnonymousAuth;

#[async_trait]
impl HttpAuth for AnonymousAuth {}

pub(crate) struct StaticAuth;

#[async_trait]
impl HttpAuth for StaticAuth {}

pub(crate) struct ProviderAuth {
    provider: String,
    resolver: Arc<dyn McpProviderTokenResolver>,
}

impl ProviderAuth {
    pub(crate) fn new(provider: String, resolver: Arc<dyn McpProviderTokenResolver>) -> Self {
        Self { provider, resolver }
    }
}

#[async_trait]
impl HttpAuth for ProviderAuth {
    fn rejection_requires_sign_in(&self, insufficient_scope: bool) -> bool {
        !insufficient_scope
    }

    async fn acquire(&self) -> Result<AuthAcquisition, McpPeerError> {
        let token =
            self.resolver.token(&self.provider).await.map_err(|_| {
                McpPeerError::Transport("provider credential resolution failed".into())
            })?;
        Ok(AuthAcquisition::plain(token))
    }
}

pub(crate) struct OAuthAuth {
    client: crate::auth::refresh::OAuthHttpClient,
}

impl OAuthAuth {
    pub(crate) fn new(client: crate::auth::refresh::OAuthHttpClient) -> Self {
        Self { client }
    }
}

#[async_trait]
impl HttpAuth for OAuthAuth {
    fn rejection_requires_sign_in(&self, _insufficient_scope: bool) -> bool {
        true
    }

    async fn acquire(&self) -> Result<AuthAcquisition, McpPeerError> {
        let opening = self.client.transport_acquire().await?;
        Ok(AuthAcquisition {
            token: opening.token().map(str::to_owned),
            oauth: Some(opening),
        })
    }

    async fn react(&self, acquisition: &AuthAcquisition) -> Result<bool, McpPeerError> {
        let Some(opening) = acquisition.oauth.as_ref() else {
            return Ok(false);
        };
        self.client.transport_react(opening).await
    }

    async fn settle(&self) {
        self.client.transport_settle().await;
    }
}
