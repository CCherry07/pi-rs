use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::auth_source::{OAuthRefreshFuture, needs_oauth_refresh};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StoredCredential {
    ApiKey {
        #[serde(default)]
        key: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        #[serde(flatten)]
        extra: BTreeMap<String, serde_json::Value>,
    },
    Oauth {
        access: String,
        refresh: String,
        expires: f64,
        #[serde(flatten)]
        extra: BTreeMap<String, serde_json::Value>,
    },
}

impl StoredCredential {
    pub fn api_key(key: impl Into<String>) -> Self {
        Self::ApiKey {
            key: Some(key.into()),
            env: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    }

    pub fn oauth(access: impl Into<String>, refresh: impl Into<String>, expires: f64) -> Self {
        Self::Oauth {
            access: access.into(),
            refresh: refresh.into(),
            expires,
            extra: BTreeMap::new(),
        }
    }

    pub fn secret(&self) -> Option<&str> {
        match self {
            Self::ApiKey { key, .. } => key.as_deref(),
            Self::Oauth { access, .. } => Some(access.as_str()),
        }
        .map(str::trim)
        .filter(|value| !value.is_empty())
    }

    pub fn is_oauth(&self) -> bool {
        matches!(self, Self::Oauth { .. })
    }

    pub fn extra_string(&self, name: &str) -> Option<&str> {
        let extra = match self {
            Self::ApiKey { extra, .. } | Self::Oauth { extra, .. } => extra,
        };
        extra.get(name).and_then(serde_json::Value::as_str)
    }

    pub fn extra_strings(&self, name: &str) -> Option<Vec<String>> {
        let extra = match self {
            Self::ApiKey { extra, .. } | Self::Oauth { extra, .. } => extra,
        };
        extra
            .get(name)?
            .as_array()?
            .iter()
            .map(|value| value.as_str().map(str::to_string))
            .collect()
    }

    pub fn environment(&self) -> Option<&BTreeMap<String, String>> {
        match self {
            Self::ApiKey { env, .. } => Some(env),
            Self::Oauth { .. } => None,
        }
    }

    pub fn kind(&self) -> &'static str {
        if self.is_oauth() { "oauth" } else { "api_key" }
    }
}

/// Converts JSON credential metadata into `RawValue` entries expected by `ProviderCredential`.
pub fn raw_metadata(
    metadata: &BTreeMap<String, serde_json::Value>,
) -> BTreeMap<String, Arc<RawValue>> {
    metadata
        .iter()
        .map(|(key, value)| {
            (
                key.clone(),
                Arc::from(
                    serde_json::value::to_raw_value(value)
                        .expect("credential metadata values serialize as JSON"),
                ),
            )
        })
        .collect()
}

/// Storage and single-flight OAuth refresh port implemented by programmable in-process
/// stores ([`CredentialStore`]) and host-provided persistence adapters (such as Coding's
/// `auth.json` file store).
#[async_trait::async_trait]
pub trait CredentialRepository: Send + Sync {
    fn read_all(&self) -> Result<BTreeMap<String, StoredCredential>, String>;

    fn read(&self, provider: &str) -> Result<Option<StoredCredential>, String> {
        Ok(self.read_all()?.remove(provider))
    }

    async fn resolve_or_refresh(
        &self,
        provider: &str,
        signal: &pi_core::AbortSignal,
        refresh: Box<dyn FnOnce(StoredCredential) -> OAuthRefreshFuture + Send>,
    ) -> Result<Option<StoredCredential>, String>;
}

/// Programmable credential container with single-flight OAuth rotation.
#[derive(Clone, Default)]
pub struct CredentialStore {
    inner: Arc<CredentialStoreInner>,
}

#[derive(Default)]
struct CredentialStoreInner {
    credentials: RwLock<BTreeMap<String, StoredCredential>>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for CredentialStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let providers = self
            .inner
            .credentials
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        formatter
            .debug_struct("CredentialStore")
            .field("providers", &providers)
            .finish()
    }
}

impl From<BTreeMap<String, StoredCredential>> for CredentialStore {
    fn from(credentials: BTreeMap<String, StoredCredential>) -> Self {
        Self {
            inner: Arc::new(CredentialStoreInner {
                credentials: RwLock::new(credentials),
                refresh_lock: tokio::sync::Mutex::new(()),
            }),
        }
    }
}

impl CredentialStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_api_key(self, provider: impl Into<String>, api_key: impl Into<String>) -> Self {
        self.with_credential(provider, StoredCredential::api_key(api_key))
    }

    pub fn with_credential(
        self,
        provider: impl Into<String>,
        credential: StoredCredential,
    ) -> Self {
        self.insert(provider, credential);
        self
    }

    pub fn insert(&self, provider: impl Into<String>, credential: StoredCredential) {
        self.inner
            .credentials
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(provider.into(), credential);
    }

    pub fn remove(&self, provider: &str) -> Option<StoredCredential> {
        self.inner
            .credentials
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(provider)
    }

    pub fn clear(&self) {
        self.inner
            .credentials
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub fn into_repository(self) -> Arc<dyn CredentialRepository> {
        Arc::new(self)
    }
}

#[async_trait::async_trait]
impl CredentialRepository for CredentialStore {
    fn read_all(&self) -> Result<BTreeMap<String, StoredCredential>, String> {
        Ok(self
            .inner
            .credentials
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone())
    }

    fn read(&self, provider: &str) -> Result<Option<StoredCredential>, String> {
        Ok(self
            .inner
            .credentials
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(provider)
            .cloned())
    }

    async fn resolve_or_refresh(
        &self,
        provider: &str,
        signal: &pi_core::AbortSignal,
        refresh: Box<dyn FnOnce(StoredCredential) -> OAuthRefreshFuture + Send>,
    ) -> Result<Option<StoredCredential>, String> {
        let credential = self.read(provider)?;
        if !needs_oauth_refresh(credential.as_ref()) {
            return Ok(credential);
        }
        let _guard = tokio::select! {
            _ = signal.wait() => return Err("credential lock wait aborted".into()),
            guard = self.inner.refresh_lock.lock() => guard,
        };
        if signal.is_aborted() {
            return Err("credential lock wait aborted".into());
        }
        let current = self.read(provider)?;
        if !needs_oauth_refresh(current.as_ref()) {
            return Ok(current);
        }
        let current = current.expect("refresh requires a stored OAuth credential");
        let refreshed = tokio::time::timeout(std::time::Duration::from_secs(60), refresh(current))
            .await
            .map_err(|_| format!("{provider} OAuth refresh timed out"))??;
        self.insert(provider.to_owned(), refreshed.clone());
        Ok(Some(refreshed))
    }
}
