use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use fs2::FileExt;

use super::{ProjectTrustError, normalize_path};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ProjectTrustUpdate {
    pub path: PathBuf,
    pub decision: Option<bool>,
}

#[derive(Clone)]
pub(super) struct ProjectTrustStore {
    path: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ProjectTrustStoreEntry {
    pub path: PathBuf,
    pub decision: bool,
}

impl ProjectTrustStore {
    pub(super) fn new(agent_dir: &Path) -> Self {
        Self {
            path: agent_dir.join("trust.json"),
        }
    }

    pub(super) fn get_entry(
        &self,
        cwd: &Path,
    ) -> Result<Option<ProjectTrustStoreEntry>, ProjectTrustError> {
        self.with_lock(|| self.get_entry_read_only(cwd))
    }

    pub(super) fn get_entry_read_only(
        &self,
        cwd: &Path,
    ) -> Result<Option<ProjectTrustStoreEntry>, ProjectTrustError> {
        let data = read_trust_file(&self.path)?;
        let mut current = normalize_path(cwd)?;
        loop {
            if let Some(Some(decision)) = data.get(&current.to_string_lossy().to_string()) {
                return Ok(Some(ProjectTrustStoreEntry {
                    path: current,
                    decision: *decision,
                }));
            }
            if !current.pop() {
                return Ok(None);
            }
        }
    }

    pub(super) fn set_many(&self, updates: &[ProjectTrustUpdate]) -> Result<(), ProjectTrustError> {
        self.with_lock(|| {
            let mut data = read_trust_file(&self.path)?;
            for update in updates {
                let key = normalize_path(&update.path)?.to_string_lossy().to_string();
                if let Some(decision) = update.decision {
                    data.insert(key, Some(decision));
                } else {
                    data.remove(&key);
                }
            }
            let json = serde_json::to_string_pretty(&data).map_err(|error| {
                ProjectTrustError::InvalidStore {
                    path: self.path.clone(),
                    message: error.to_string(),
                }
            })?;
            write_trust_file(&self.path, &json)?;
            Ok(())
        })
    }

    #[cfg(test)]
    pub(super) fn set(&self, cwd: &Path, decision: Option<bool>) -> Result<(), ProjectTrustError> {
        self.set_many(&[ProjectTrustUpdate {
            path: cwd.to_path_buf(),
            decision,
        }])
    }

    fn with_lock<T>(
        &self,
        operation: impl FnOnce() -> Result<T, ProjectTrustError>,
    ) -> Result<T, ProjectTrustError> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|source| ProjectTrustError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        let lock_name = self.path.file_name().map_or_else(
            || "trust.json.lock".into(),
            |name| format!("{}.lock", name.to_string_lossy()),
        );
        let lock_path = parent.join(lock_name);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| ProjectTrustError::Io {
                path: lock_path.clone(),
                source,
            })?;
        file.lock_exclusive()
            .map_err(|source| ProjectTrustError::Io {
                path: lock_path.clone(),
                source,
            })?;
        let result = operation();
        let unlock_result = FileExt::unlock(&file).map_err(|source| ProjectTrustError::Io {
            path: lock_path,
            source,
        });
        let value = result?;
        unlock_result?;
        Ok(value)
    }
}

fn read_trust_file(path: &Path) -> Result<BTreeMap<String, Option<bool>>, ProjectTrustError> {
    let json = match fs::read_to_string(path) {
        Ok(json) => json,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeMap::new());
        }
        Err(source) => {
            return Err(ProjectTrustError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if json.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_str(&json).map_err(|error| ProjectTrustError::InvalidStore {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}

fn write_trust_file(path: &Path, json: &str) -> Result<(), ProjectTrustError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut file =
        tempfile::NamedTempFile::new_in(parent).map_err(|source| ProjectTrustError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    file.write_all(json.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .and_then(|_| file.as_file().sync_all())
        .map_err(|source| ProjectTrustError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    file.persist(path)
        .map(|_| ())
        .map_err(|error| ProjectTrustError::Io {
            path: path.to_path_buf(),
            source: error.error,
        })
}
