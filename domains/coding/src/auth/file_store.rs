//! Coding's file-locked `<agent_dir>/auth.json` implementation of `pi::CredentialRepository`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pi::provider::{
    CredentialRepository, OAuthRefreshFuture, StoredCredential, needs_oauth_refresh,
};

#[derive(Clone, Debug)]
pub(crate) struct FileCredentialRepository {
    agent_dir: PathBuf,
}

impl FileCredentialRepository {
    pub(crate) fn new(agent_dir: impl Into<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            agent_dir: agent_dir.into(),
        })
    }
}

#[async_trait::async_trait]
impl CredentialRepository for FileCredentialRepository {
    fn read_all(&self) -> Result<BTreeMap<String, StoredCredential>, String> {
        read_credentials(&self.agent_dir.join("auth.json"))
    }

    fn read(&self, provider: &str) -> Result<Option<StoredCredential>, String> {
        read_stored_credential(&self.agent_dir, provider)
    }

    async fn resolve_or_refresh(
        &self,
        provider: &str,
        signal: &pi_core::AbortSignal,
        refresh: Box<dyn FnOnce(StoredCredential) -> OAuthRefreshFuture + Send>,
    ) -> Result<Option<StoredCredential>, String> {
        use fs2::FileExt;
        let credential = read_stored_credential(&self.agent_dir, provider)?;
        if !needs_oauth_refresh(credential.as_ref()) {
            return Ok(credential);
        }
        let lock = open_lock(&self.agent_dir)?;
        loop {
            match lock.try_lock_exclusive() {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    tokio::select! {
                        _ = signal.wait() => return Err("credential lock wait aborted".into()),
                        _ = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
                    }
                }
                Err(error) => return Err(format!("failed to lock credentials: {error}")),
            }
        }
        if signal.is_aborted() {
            return Err("credential lock wait aborted".into());
        }
        let mut credentials = read_credentials(&self.agent_dir.join("auth.json"))?;
        let current = credentials.get(provider).cloned();
        if !needs_oauth_refresh(current.as_ref()) {
            return Ok(current);
        }
        let current = current.expect("refresh requires a stored OAuth credential");
        let refreshed = tokio::time::timeout(std::time::Duration::from_secs(60), refresh(current))
            .await
            .map_err(|_| format!("{provider} OAuth refresh timed out"))??;
        credentials.insert(provider.to_owned(), refreshed.clone());
        save_credentials(&self.agent_dir, &credentials)?;
        Ok(Some(refreshed))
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

fn open_lock(agent_dir: &Path) -> Result<std::fs::File, String> {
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

fn save_credentials(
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

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use pi::provider::AuthCredentialSource;

    use super::*;

    fn oauth(access: &str, expires: f64) -> StoredCredential {
        StoredCredential::Oauth {
            access: access.into(),
            refresh: "rotating-refresh".into(),
            expires,
            extra: BTreeMap::from([("custom".into(), serde_json::json!(true))]),
        }
    }

    #[tokio::test]
    async fn concurrent_requests_refresh_once_and_persist_before_unlocking() {
        let directory = tempfile::tempdir().unwrap();
        modify_credentials(directory.path(), |credentials| {
            credentials.insert("test".into(), oauth("old", 0.0));
        })
        .unwrap();
        let source =
            AuthCredentialSource::new(FileCredentialRepository::new(directory.path()), "test");
        let calls = Arc::new(AtomicUsize::new(0));
        let (_, signal) = pi_core::AbortHandle::new();
        let resolve = || {
            let source = source.clone();
            let calls = calls.clone();
            let signal = signal.clone();
            tokio::spawn(async move {
                source
                    .resolve_stored_with(&signal, move |_| async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                        Ok(oauth("new", f64::MAX))
                    })
                    .await
                    .unwrap()
                    .unwrap()
            })
        };
        let (one, two) = tokio::join!(resolve(), resolve());
        assert_eq!(one.unwrap().secret(), Some("new"));
        assert_eq!(two.unwrap().secret(), Some("new"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            read_stored_credential(directory.path(), "test")
                .unwrap()
                .unwrap()
                .secret(),
            Some("new")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(directory.path().join("auth.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[tokio::test]
    async fn cancellation_after_refresh_starts_preserves_rotated_credentials() {
        let directory = tempfile::tempdir().unwrap();
        modify_credentials(directory.path(), |credentials| {
            credentials.insert("test".into(), oauth("old", 0.0));
        })
        .unwrap();
        let source =
            AuthCredentialSource::new(FileCredentialRepository::new(directory.path()), "test");
        let (abort, signal) = pi_core::AbortHandle::new();
        let result = source
            .resolve_stored_with(&signal, move |_| async move {
                abort.abort();
                Ok(oauth("rotated", f64::MAX))
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.secret(), Some("rotated"));
        assert_eq!(
            read_stored_credential(directory.path(), "test")
                .unwrap()
                .unwrap()
                .secret(),
            Some("rotated")
        );
    }

    #[tokio::test]
    async fn failed_refresh_preserves_previous_credential() {
        let directory = tempfile::tempdir().unwrap();
        modify_credentials(directory.path(), |credentials| {
            credentials.insert("test".into(), oauth("old", 0.0));
        })
        .unwrap();
        let source =
            AuthCredentialSource::new(FileCredentialRepository::new(directory.path()), "test");
        let (_, signal) = pi_core::AbortHandle::new();
        assert!(
            source
                .resolve_stored_with(&signal, |_| async { Err("unavailable".into()) })
                .await
                .is_err()
        );
        assert_eq!(
            read_stored_credential(directory.path(), "test")
                .unwrap()
                .unwrap()
                .secret(),
            Some("old")
        );
    }
}
