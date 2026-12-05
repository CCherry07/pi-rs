use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::auth_store::{CredentialRepository, StoredCredential, raw_metadata};
use super::credentials::{CredentialKind, CredentialSource, ProviderCredential};

pub type OAuthRefreshFuture =
    Pin<Box<dyn Future<Output = Result<StoredCredential, String>> + Send>>;

/// Explicit environment-variable lookup function. Programmable callers omit this (`None`)
/// so ambient OS process variables never leak across tenants; CLI hosts supply
/// [`process_env_lookup`] or [`map_env_lookup`].
pub type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Returns an [`EnvLookup`] that reads non-empty values from `std::env::var`.
pub fn process_env_lookup() -> EnvLookup {
    Arc::new(|name| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    })
}

/// Returns an [`EnvLookup`] backed by an explicit in-process map.
pub fn map_env_lookup(values: BTreeMap<String, String>) -> EnvLookup {
    Arc::new(move |name| {
        values
            .get(name)
            .cloned()
            .filter(|value| !value.trim().is_empty())
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialPrecedence {
    EnvironmentFirst,
    StoredFirst,
}

/// Pluggable OAuth token refresher invoked under a [`CredentialRepository`]'s single-flight lock.
#[async_trait::async_trait]
pub trait OAuthRefresher: Send + Sync {
    async fn refresh(
        &self,
        repository: &dyn CredentialRepository,
        provider: &str,
        credential: StoredCredential,
    ) -> Result<StoredCredential, String>;
}

/// Domain-neutral [`CredentialSource`] backed by a [`CredentialRepository`].
/// Performs no ambient `std::env::var` lookups unless an explicit [`EnvLookup`] is attached.
#[derive(Clone)]
pub struct AuthCredentialSource {
    repository: Arc<dyn CredentialRepository>,
    provider: String,
    explicit: Option<String>,
    environment: Vec<(String, CredentialKind)>,
    env_lookup: Option<EnvLookup>,
    precedence: CredentialPrecedence,
    refresher: Option<Arc<dyn OAuthRefresher>>,
}

impl AuthCredentialSource {
    pub fn new(repository: Arc<dyn CredentialRepository>, provider: impl Into<String>) -> Self {
        Self {
            repository,
            provider: provider.into(),
            explicit: None,
            environment: Vec::new(),
            env_lookup: None,
            precedence: CredentialPrecedence::EnvironmentFirst,
            refresher: None,
        }
    }

    pub fn with_explicit_key(mut self, explicit: Option<String>) -> Self {
        self.explicit = explicit;
        self
    }

    pub fn with_environment(
        mut self,
        environment: Vec<(String, CredentialKind)>,
        env_lookup: Option<EnvLookup>,
    ) -> Self {
        self.environment = environment;
        self.env_lookup = env_lookup;
        self
    }

    pub fn with_precedence(mut self, precedence: CredentialPrecedence) -> Self {
        self.precedence = precedence;
        self
    }

    pub fn with_refresher(mut self, refresher: Arc<dyn OAuthRefresher>) -> Self {
        self.refresher = Some(refresher);
        self
    }

    fn lookup_env(&self, name: &str) -> Option<String> {
        self.env_lookup.as_ref().and_then(|lookup| lookup(name))
    }
}

#[async_trait::async_trait]
impl CredentialSource for AuthCredentialSource {
    async fn check(
        &self,
        signal: &pi_core::AbortSignal,
    ) -> Result<Option<ProviderCredential>, pi_plugin::ProviderError> {
        if signal.is_aborted() {
            return Err(pi_plugin::ProviderError::Aborted);
        }
        if let Some(credential) = self.configured_credential()? {
            return Ok(Some(credential));
        }
        let stored = self.repository.read(&self.provider).map_err(|_| {
            pi_plugin::ProviderError::Failure(format!(
                "Credential store read failed for {}",
                self.provider
            ))
        })?;
        Ok(stored.and_then(|value| {
            let secret = source_secret(&value)?;
            let kind = if value.is_oauth() {
                CredentialKind::OAuth
            } else {
                CredentialKind::ApiKey
            };
            let metadata = match value {
                StoredCredential::ApiKey { env, mut extra, .. } => {
                    extra.insert("env".into(), serde_json::json!(env));
                    extra
                }
                StoredCredential::Oauth { extra, .. } => extra,
            };
            Some(ProviderCredential {
                secret,
                kind,
                metadata: raw_metadata(&metadata),
            })
        }))
    }

    async fn resolve(
        &self,
        signal: &pi_core::AbortSignal,
    ) -> Result<Option<ProviderCredential>, pi_plugin::ProviderError> {
        if let Some(credential) = self.configured_credential()? {
            return Ok(Some(credential));
        }
        let source = self.clone();
        let lock_signal = signal.clone();
        // A detached refresh must finish persisting a rotated token even when
        // the caller aborts. Cancellation still interrupts waiting for the lock.
        let task = tokio::spawn(async move { source.resolve_stored(&lock_signal).await });
        let credential = tokio::select! {
            _ = signal.wait() => return Err(pi_plugin::ProviderError::Aborted),
            result = task => result
                .map_err(|error| pi_plugin::ProviderError::Failure(error.to_string()))?
                .map_err(pi_plugin::ProviderError::Failure)?,
        };
        Ok(credential.and_then(|value| {
            let secret = source_secret(&value)?;
            let kind = if value.is_oauth() {
                CredentialKind::OAuth
            } else {
                CredentialKind::ApiKey
            };
            let mut metadata = match value {
                StoredCredential::ApiKey { env, mut extra, .. } => {
                    extra.insert("env".into(), serde_json::json!(env));
                    extra
                }
                StoredCredential::Oauth { extra, .. } => extra,
            };
            if self.provider == "github-copilot"
                && let Some(domain) = self.lookup_env("GITHUB_COPILOT_ENTERPRISE_DOMAIN")
            {
                metadata.insert("enterpriseUrl".into(), serde_json::json!(domain));
            }
            Some(ProviderCredential {
                secret,
                kind,
                metadata: raw_metadata(&metadata),
            })
        }))
    }
}

impl AuthCredentialSource {
    fn configured_credential(
        &self,
    ) -> Result<Option<ProviderCredential>, pi_plugin::ProviderError> {
        if self.explicit.is_none()
            && self.precedence == CredentialPrecedence::StoredFirst
            && self
                .repository
                .read(&self.provider)
                .map_err(pi_plugin::ProviderError::Failure)?
                .as_ref()
                .and_then(source_secret)
                .is_some()
        {
            return Ok(None);
        }
        let cloudflare = if self.provider.starts_with("cloudflare-") {
            self.repository
                .read(&self.provider)
                .map_err(pi_plugin::ProviderError::Failure)?
        } else {
            None
        };
        let configured = self
            .explicit
            .clone()
            .map(|key| (key, CredentialKind::ApiKey))
            .or_else(|| {
                cloudflare
                    .as_ref()?
                    .secret()
                    .map(|key| (key.to_owned(), CredentialKind::ApiKey))
            })
            .or_else(|| {
                let lookup = self.env_lookup.as_ref()?;
                self.environment
                    .iter()
                    .find_map(|(key, kind)| lookup(key).map(|value| (value, kind.clone())))
            });
        if let Some((secret, kind)) = configured {
            let mut metadata = BTreeMap::new();
            if self.provider == "github-copilot" && self.explicit.is_none() {
                let stored = self
                    .repository
                    .read(&self.provider)
                    .map_err(pi_plugin::ProviderError::Failure)?;
                let domain = self
                    .lookup_env("GITHUB_COPILOT_ENTERPRISE_DOMAIN")
                    .or_else(|| {
                        stored
                            .as_ref()?
                            .extra_string("enterpriseUrl")
                            .map(str::to_owned)
                    });
                if let Some(domain) = domain {
                    metadata.insert("enterpriseUrl".into(), serde_json::json!(domain));
                }
            }
            if let Some(StoredCredential::ApiKey { env, .. }) = cloudflare {
                metadata.insert("env".into(), serde_json::json!(env));
            }
            return Ok(Some(ProviderCredential {
                secret,
                kind,
                metadata: raw_metadata(&metadata),
            }));
        }
        Ok(None)
    }

    pub async fn resolve_stored(
        &self,
        signal: &pi_core::AbortSignal,
    ) -> Result<Option<StoredCredential>, String> {
        let repository = Arc::clone(&self.repository);
        let provider = self.provider.clone();
        let refresher = self.refresher.clone();
        self.resolve_stored_with(signal, move |credential| async move {
            match refresher {
                Some(refresher) => {
                    refresher
                        .refresh(repository.as_ref(), &provider, credential)
                        .await
                }
                None => Err(format!(
                    "provider {provider} does not have an OAuth refresher configured"
                )),
            }
        })
        .await
    }

    pub async fn resolve_stored_with<F, Fut>(
        &self,
        signal: &pi_core::AbortSignal,
        refresh: F,
    ) -> Result<Option<StoredCredential>, String>
    where
        F: FnOnce(StoredCredential) -> Fut + Send + 'static,
        Fut: Future<Output = Result<StoredCredential, String>> + Send + 'static,
    {
        self.repository
            .resolve_or_refresh(
                &self.provider,
                signal,
                Box::new(move |credential| Box::pin(refresh(credential))),
            )
            .await
    }
}

fn source_secret(credential: &StoredCredential) -> Option<String> {
    credential.secret().map(str::to_owned).or_else(|| {
        credential
            .environment()
            .is_some_and(|env| !env.is_empty())
            .then(String::new)
    })
}

pub fn needs_oauth_refresh(credential: Option<&StoredCredential>) -> bool {
    matches!(
        credential,
        Some(StoredCredential::Oauth { expires, .. })
            if *expires <= pi_utils::time::unix_timestamp_ms_u64() as f64 + 300_000.0
    )
}

/// Computes an RFC 7636 S256 PKCE code challenge (URL-safe base64 without padding).
pub fn pkce_s256_challenge(verifier: &str) -> String {
    use sha2::{Digest, Sha256};

    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let digest = Sha256::digest(verifier.as_bytes());
    let mut output = String::with_capacity(43);
    let mut index = 0;
    while index + 3 <= digest.len() {
        let chunk = ((u32::from(digest[index])) << 16)
            | ((u32::from(digest[index + 1])) << 8)
            | u32::from(digest[index + 2]);
        output.push(ALPHABET[((chunk >> 18) & 0x3f) as usize] as char);
        output.push(ALPHABET[((chunk >> 12) & 0x3f) as usize] as char);
        output.push(ALPHABET[((chunk >> 6) & 0x3f) as usize] as char);
        output.push(ALPHABET[(chunk & 0x3f) as usize] as char);
        index += 3;
    }
    let rem = digest.len() - index;
    if rem == 1 {
        let chunk = (u32::from(digest[index])) << 16;
        output.push(ALPHABET[((chunk >> 18) & 0x3f) as usize] as char);
        output.push(ALPHABET[((chunk >> 12) & 0x3f) as usize] as char);
    } else if rem == 2 {
        let chunk = ((u32::from(digest[index])) << 16) | ((u32::from(digest[index + 1])) << 8);
        output.push(ALPHABET[((chunk >> 18) & 0x3f) as usize] as char);
        output.push(ALPHABET[((chunk >> 12) & 0x3f) as usize] as char);
        output.push(ALPHABET[((chunk >> 6) & 0x3f) as usize] as char);
    }
    output
}

/// Expands a configured API-key reference using an explicit [`EnvLookup`].
/// When `env_lookup` is `None`, `$VAR` expressions return `None` and literal keys pass through.
pub fn resolve_configured_api_key_with(
    configured: &str,
    env_lookup: Option<&EnvLookup>,
) -> Option<String> {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(lookup) = env_lookup
        && let Some(value) = lookup(trimmed)
    {
        return Some(value);
    }
    if let Some(rest) = trimmed.strip_prefix('$') {
        let name = rest
            .strip_prefix('{')
            .and_then(|inner| inner.strip_suffix('}'))
            .unwrap_or(rest);
        return env_lookup.and_then(|lookup| lookup(name));
    }
    if trimmed.starts_with('!') {
        return None;
    }
    Some(trimmed.to_string())
}

/// Expands a configured API-key reference against process environment variables.
pub fn resolve_configured_api_key(configured: &str) -> Option<String> {
    let lookup = process_env_lookup();
    resolve_configured_api_key_with(configured, Some(&lookup))
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::CredentialStore;

    fn oauth(access: &str, expires: f64) -> StoredCredential {
        StoredCredential::Oauth {
            access: access.into(),
            refresh: "rotating-refresh".into(),
            expires,
            extra: BTreeMap::from([("custom".into(), serde_json::json!(true))]),
        }
    }

    #[tokio::test]
    async fn default_source_ignores_process_env_until_explicit_lookup_is_supplied() {
        assert!(std::env::var("PATH").is_ok());
        let repo = CredentialStore::new().into_repository();
        let (_, signal) = pi_core::AbortHandle::new();

        let isolated = AuthCredentialSource::new(repo.clone(), "openai")
            .with_environment(vec![("PATH".into(), CredentialKind::ApiKey)], None);
        assert!(isolated.resolve(&signal).await.unwrap().is_none());

        let with_map = AuthCredentialSource::new(repo, "openai").with_environment(
            vec![("OPENAI_API_KEY".into(), CredentialKind::ApiKey)],
            Some(map_env_lookup(BTreeMap::from([(
                "OPENAI_API_KEY".into(),
                "injected-env-key".into(),
            )]))),
        );
        assert_eq!(
            with_map.resolve(&signal).await.unwrap().unwrap().secret,
            "injected-env-key"
        );
    }

    #[tokio::test]
    async fn credential_store_supports_single_flight_oauth_refresh_and_cloudflare_precedence() {
        let store = CredentialStore::new()
            .with_credential(
                "cloudflare-ai-gateway",
                StoredCredential::ApiKey {
                    key: Some("saved-key".into()),
                    env: BTreeMap::from([("CLOUDFLARE_ACCOUNT_ID".into(), "saved-account".into())]),
                    extra: BTreeMap::new(),
                },
            )
            .with_credential("anthropic", oauth("stale-token", 0.0));
        let repo = store.clone().into_repository();
        let (_, signal) = pi_core::AbortHandle::new();

        for (explicit, expected) in [(None, "saved-key"), (Some("explicit".into()), "explicit")] {
            let source = AuthCredentialSource::new(repo.clone(), "cloudflare-ai-gateway")
                .with_explicit_key(explicit)
                .with_environment(
                    vec![("CF_TOKEN".into(), CredentialKind::ApiKey)],
                    Some(map_env_lookup(BTreeMap::from([(
                        "CF_TOKEN".into(),
                        "ambient-env-key".into(),
                    )]))),
                );
            let resolved = source.resolve(&signal).await.unwrap().unwrap();
            assert_eq!(resolved.secret, expected);
            let env_meta: serde_json::Value =
                serde_json::from_str(resolved.metadata.get("env").unwrap().get()).unwrap();
            assert_eq!(env_meta["CLOUDFLARE_ACCOUNT_ID"], "saved-account");
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let oauth_source = AuthCredentialSource::new(repo, "anthropic");
        let spawn_refresh = || {
            let source = oauth_source.clone();
            let calls = calls.clone();
            let signal = signal.clone();
            tokio::spawn(async move {
                source
                    .resolve_stored_with(&signal, move |_| async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                        Ok(oauth("fresh-token", f64::MAX))
                    })
                    .await
                    .unwrap()
                    .unwrap()
            })
        };
        let (one, two) = tokio::join!(spawn_refresh(), spawn_refresh());
        assert_eq!(one.unwrap().secret(), Some("fresh-token"));
        assert_eq!(two.unwrap().secret(), Some("fresh-token"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            store.read("anthropic").unwrap().unwrap().secret(),
            Some("fresh-token")
        );
    }
}
