use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use fs2::FileExt;
use serde_json::{Map, Value};

use crate::{SettingsError, document};

pub(crate) fn replace_top_level(
    path: &Path,
    key: &str,
    value: Value,
) -> Result<Map<String, Value>, SettingsError> {
    update_document(path, |current| {
        current.insert(key.to_string(), value);
        Ok(())
    })
}

pub(crate) fn set_or_remove_top_level(
    path: &Path,
    key: &str,
    value: Option<Value>,
) -> Result<Map<String, Value>, SettingsError> {
    update_document(path, |current| {
        if let Some(value) = value {
            current.insert(key.to_string(), value);
        } else {
            current.remove(key);
        }
        Ok(())
    })
}

pub(crate) fn set_or_remove_nested_field(
    path: &Path,
    object_key: &str,
    field_key: &str,
    value: Option<Value>,
) -> Result<Map<String, Value>, SettingsError> {
    update_document(path, |current| {
        if let Some(value) = value {
            let object = current
                .entry(object_key.to_string())
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .ok_or_else(|| SettingsError::InvalidDocument {
                    path: path.to_path_buf(),
                    message: format!("{object_key} must be an object"),
                })?;
            object.insert(field_key.to_string(), value);
        } else if let Some(object) = current.get_mut(object_key).and_then(Value::as_object_mut) {
            object.remove(field_key);
            if object.is_empty() {
                current.remove(object_key);
            }
        }
        Ok(())
    })
}

pub(crate) fn patch_object(
    path: &Path,
    key: &str,
    fields: Map<String, Value>,
) -> Result<Map<String, Value>, SettingsError> {
    patch_object_with_removals(path, key, None, fields, &[])
}

pub(crate) fn patch_object_with_removals(
    path: &Path,
    key: &str,
    legacy_seed_key: Option<&str>,
    fields: Map<String, Value>,
    removals: &[&str],
) -> Result<Map<String, Value>, SettingsError> {
    update_document(path, |current| {
        if !current.contains_key(key)
            && let Some(seed) = legacy_seed_key
            && let Some(existing) = current.get(seed).and_then(Value::as_object).cloned()
        {
            current.insert(key.to_string(), Value::Object(existing));
        }
        let object = current
            .entry(key.to_string())
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .ok_or_else(|| SettingsError::InvalidDocument {
                path: path.to_path_buf(),
                message: format!("{key} must be an object"),
            })?;
        for remove_key in removals {
            object.remove(*remove_key);
        }
        object.extend(fields);
        Ok(())
    })
}

pub(crate) fn append_unique_nested_string_array(
    path: &Path,
    object_key: &str,
    field_key: &str,
    item: &str,
) -> Result<(Map<String, Value>, bool), SettingsError> {
    let parent = path
        .parent()
        .ok_or_else(|| SettingsError::InvalidDocument {
            path: path.to_path_buf(),
            message: "settings path has no parent directory".to_string(),
        })?;
    fs::create_dir_all(parent).map_err(|source| SettingsError::Io {
        operation: "create settings directory for",
        path: parent.to_path_buf(),
        source,
    })?;
    let guard = FileGuard::acquire(&lock_path(path))?;
    let mut current = document::read(path)?;
    let object = current
        .entry(object_key.to_string())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| SettingsError::InvalidDocument {
            path: path.to_path_buf(),
            message: format!("{object_key} must be an object"),
        })?;
    let array = object
        .entry(field_key.to_string())
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| SettingsError::InvalidDocument {
            path: path.to_path_buf(),
            message: format!("{object_key}.{field_key} must be an array of strings"),
        })?;
    let already_present = array
        .iter()
        .any(|entry| entry.as_str().map(str::trim) == Some(item));
    if already_present {
        drop(guard);
        return Ok((current, false));
    }
    array.push(Value::String(item.to_string()));
    persist(path, &current)?;
    drop(guard);
    Ok((current, true))
}

fn update_document(
    path: &Path,
    update: impl FnOnce(&mut Map<String, Value>) -> Result<(), SettingsError>,
) -> Result<Map<String, Value>, SettingsError> {
    let parent = path
        .parent()
        .ok_or_else(|| SettingsError::InvalidDocument {
            path: path.to_path_buf(),
            message: "settings path has no parent directory".to_string(),
        })?;
    fs::create_dir_all(parent).map_err(|source| SettingsError::Io {
        operation: "create settings directory for",
        path: parent.to_path_buf(),
        source,
    })?;
    let guard = FileGuard::acquire(&lock_path(path))?;
    let mut current = document::read(path)?;
    update(&mut current)?;
    persist(path, &current)?;
    drop(guard);
    Ok(current)
}

fn persist(path: &Path, document: &Map<String, Value>) -> Result<(), SettingsError> {
    let parent = path.parent().expect("validated settings parent");
    let mut encoded =
        serde_json::to_vec_pretty(document).map_err(|error| SettingsError::Encode {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    encoded.push(b'\n');
    let mut temporary =
        tempfile::NamedTempFile::new_in(parent).map_err(|source| SettingsError::Io {
            operation: "create temporary file for",
            path: path.to_path_buf(),
            source,
        })?;
    temporary
        .write_all(&encoded)
        .and_then(|_| temporary.flush())
        .and_then(|_| temporary.as_file().sync_all())
        .map_err(|source| SettingsError::Io {
            operation: "write",
            path: path.to_path_buf(),
            source,
        })?;
    temporary.persist(path).map_err(|error| SettingsError::Io {
        operation: "replace",
        path: path.to_path_buf(),
        source: error.error,
    })?;
    sync_directory(parent, path)
}

fn sync_directory(directory: &Path, settings_path: &Path) -> Result<(), SettingsError> {
    #[cfg(unix)]
    {
        File::open(directory)
            .and_then(|directory| directory.sync_all())
            .map_err(|source| SettingsError::Io {
                operation: "sync directory for",
                path: settings_path.to_path_buf(),
                source,
            })?;
    }
    Ok(())
}

fn lock_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map_or_else(|| "settings.json".into(), std::ffi::OsString::from);
    name.push(".lock");
    path.with_file_name(name)
}

struct FileGuard {
    file: File,
}

impl FileGuard {
    fn acquire(path: &Path) -> Result<Self, SettingsError> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .map_err(|source| SettingsError::Io {
                operation: "open lock for",
                path: path.to_path_buf(),
                source,
            })?;
        file.lock_exclusive().map_err(|source| SettingsError::Io {
            operation: "lock",
            path: path.to_path_buf(),
            source,
        })?;
        Ok(Self { file })
    }
}

impl Drop for FileGuard {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}
