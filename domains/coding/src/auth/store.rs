use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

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

pub(crate) fn raw_metadata(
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

impl StoredCredential {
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

pub fn read_stored_credential(
    agent_dir: &Path,
    provider: &str,
) -> Result<Option<StoredCredential>, String> {
    Ok(read_credentials(&agent_dir.join("auth.json"))?.remove(provider))
}

pub fn read_credentials(path: &Path) -> Result<BTreeMap<String, StoredCredential>, String> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(format!("failed to read {}: {error}", path.display())),
    };
    serde_json::from_str(&content).map_err(|error| format!("invalid {}: {error}", path.display()))
}

/// Shared atomic credential store used by login/logout and request-time refresh.
/// The same sibling lock spans read, network refresh, and durable replacement.
pub fn modify_credentials<T>(
    agent_dir: &Path,
    update: impl FnOnce(&mut BTreeMap<String, StoredCredential>) -> T,
) -> Result<T, String> {
    use fs2::FileExt;
    let lock = open_lock(agent_dir)?;
    lock.lock_exclusive()
        .map_err(|error| format!("failed to lock credentials: {error}"))?;
    let mut credentials = read_credentials(&agent_dir.join("auth.json"))?;
    let result = update(&mut credentials);
    save_credentials(agent_dir, &credentials)?;
    Ok(result)
}

pub(super) fn open_lock(agent_dir: &Path) -> Result<std::fs::File, String> {
    std::fs::create_dir_all(agent_dir)
        .map_err(|error| format!("failed to create credential directory: {error}"))?;
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(agent_dir.join("auth.json.lock"))
        .map_err(|error| format!("failed to open credential lock: {error}"))
}

pub(super) fn save_credentials(
    agent_dir: &Path,
    credentials: &BTreeMap<String, StoredCredential>,
) -> Result<(), String> {
    use std::io::Write;
    let mut file = tempfile::NamedTempFile::new_in(agent_dir).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|error| error.to_string())?;
    }
    serde_json::to_writer_pretty(&mut file, credentials).map_err(|error| error.to_string())?;
    file.write_all(b"\n")
        .and_then(|_| file.as_file().sync_all())
        .map_err(|error| error.to_string())?;
    file.persist(agent_dir.join("auth.json"))
        .map_err(|error| error.to_string())?;
    Ok(())
}
