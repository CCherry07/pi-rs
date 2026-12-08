//! Optional, domain-neutral settings persistence port for [`crate::TidyPlugin`].
//!
//! Pure programmable SDK callers construct [`crate::TidyPlugin::new`] with no store attached
//! (zero disk, zero host settings assumptions). Hosts that persist tidy preferences (such as
//! Coding's `settings.json`) inject a [`TidySettingsStore`] implementation via
//! [`crate::TidyPlugin::from_store`] or [`crate::TidyPlugin::with_store`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use pi_core::Environment;
use serde_json::{Map, Value};

/// Metadata describing one settings scope exposed by a [`TidySettingsStore`].
///
/// Scopes are ordered from lowest precedence (index 0) to highest precedence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TidySettingsScopeInfo {
    /// Stable, case-insensitive scope identifier accepted by `/tidy <scope> ...`
    /// (for example `"global"` or `"project"`).
    pub id: String,
    /// Human-readable display label.
    pub label: String,
    /// Optional human-readable storage location shown in overlay footers and notices.
    pub location: Option<String>,
    /// Whether this scope currently accepts writes.
    pub writable: bool,
    /// Human-readable explanation when `writable` is `false`.
    pub unavailable_reason: Option<String>,
    /// Whether this scope is the host's default write scope when no higher-precedence
    /// writable scope already defines tidy settings.
    pub is_default: bool,
}

impl TidySettingsScopeInfo {
    pub fn writable(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            location: None,
            writable: true,
            unavailable_reason: None,
            is_default: false,
        }
    }

    pub fn read_only(
        id: impl Into<String>,
        label: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            location: None,
            writable: false,
            unavailable_reason: Some(reason.into()),
            is_default: false,
        }
    }

    pub fn with_location(mut self, location: impl Into<String>) -> Self {
        self.location = Some(location.into());
        self
    }

    pub fn with_default(mut self, is_default: bool) -> Self {
        self.is_default = is_default;
        self
    }
}

/// Deep-merges two tidy JSON settings values (`base < overlay`).
pub(crate) fn merge_settings_values(
    base: Option<&Value>,
    overlay: Option<&Value>,
) -> Option<Value> {
    match (base, overlay) {
        (None, None) => None,
        (Some(value), None) => Some(value.clone()),
        (None, Some(value)) => Some(value.clone()),
        (Some(Value::Object(base_obj)), Some(Value::Object(overlay_obj))) => {
            let mut merged = base_obj.clone();
            for (key, value) in overlay_obj {
                let next = match (merged.get(key), value) {
                    (Some(Value::Object(_)), Value::Object(_)) => {
                        merge_settings_values(merged.get(key), Some(value))
                            .unwrap_or_else(|| value.clone())
                    }
                    _ => value.clone(),
                };
                merged.insert(key.clone(), next);
            }
            Some(Value::Object(merged))
        }
        (Some(_), Some(value)) => Some(value.clone()),
    }
}

/// Applies one sparse JSON patch onto an optional base tidy object.
///
/// Non-null keys merge into the object; keys set to `Value::Null` are removed; passing
/// `Value::Null` as the entire patch clears the object (`Ok(None)`).
pub(crate) fn apply_settings_patch(
    base: Option<&Value>,
    patch: Value,
) -> Result<Option<Value>, String> {
    match patch {
        Value::Null => Ok(None),
        Value::Object(incoming) => {
            let mut existing = match base {
                None => Map::new(),
                Some(Value::Object(obj)) => obj.clone(),
                Some(_) => {
                    return Err("tidy settings value is not a JSON object".to_string());
                }
            };
            for (key, value) in incoming {
                if value.is_null() {
                    existing.remove(&key);
                } else {
                    existing.insert(key, value);
                }
            }
            Ok(Some(Value::Object(existing)))
        }
        other => Ok(Some(other)),
    }
}

/// Optional persistence adapter injected into [`crate::TidyPlugin`] by hosts that persist tidy
/// settings across generations.
pub trait TidySettingsStore: Send + Sync {
    /// Returns the effective merged tidy JSON value across all active scopes.
    fn get_effective(&self) -> Result<Option<Value>, String>;

    /// Atomically patches the host's default writable scope.
    fn patch_default(&self, patch: Value) -> Result<(), String>;

    /// Lists layered scopes ordered from lowest precedence to highest precedence.
    fn scopes(&self) -> Vec<TidySettingsScopeInfo> {
        vec![TidySettingsScopeInfo::writable("default", "default").with_default(true)]
    }

    /// Reads the raw JSON value stored directly in one named scope without merging lower scopes.
    fn get_in_scope(&self, scope: &str) -> Result<Option<Value>, String> {
        let scopes = self.scopes();
        if scopes.len() == 1 && scopes[0].id.eq_ignore_ascii_case(scope) {
            self.get_effective()
        } else {
            Err(format!("unknown settings scope `{scope}`"))
        }
    }

    /// Atomically patches the named scope.
    fn patch_in_scope(&self, scope: &str, patch: Value) -> Result<(), String> {
        let scopes = self.scopes();
        if scopes.len() == 1 && scopes[0].id.eq_ignore_ascii_case(scope) {
            self.patch_default(patch)
        } else {
            Err(format!("unknown settings scope `{scope}`"))
        }
    }
}

/// Thread-safe in-memory [`TidySettingsStore`] for programmable embedders and tests.
#[derive(Debug)]
pub struct InMemoryTidySettingsStore {
    scopes: Vec<TidySettingsScopeInfo>,
    scoped_values: RwLock<BTreeMap<String, Value>>,
}

impl Default for InMemoryTidySettingsStore {
    fn default() -> Self {
        Self {
            scopes: vec![TidySettingsScopeInfo::writable("default", "default").with_default(true)],
            scoped_values: RwLock::new(BTreeMap::new()),
        }
    }
}

impl InMemoryTidySettingsStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_scopes(mut self, scopes: Vec<TidySettingsScopeInfo>) -> Self {
        if !scopes.is_empty() {
            self.scopes = scopes;
        }
        self
    }

    fn default_scope_id(&self) -> String {
        self.scopes
            .iter()
            .find(|scope| scope.is_default)
            .or_else(|| self.scopes.first())
            .map(|scope| scope.id.clone())
            .unwrap_or_else(|| "default".to_string())
    }

    fn find_scope(&self, scope: &str) -> Option<&TidySettingsScopeInfo> {
        self.scopes
            .iter()
            .find(|candidate| candidate.id.eq_ignore_ascii_case(scope))
    }

    pub fn with_value(self, value: Value) -> Self {
        let default_scope = self.default_scope_id();
        self.with_scoped_value(default_scope, value)
    }

    pub fn with_scoped_value(self, scope: impl Into<String>, value: Value) -> Self {
        let scope_id = scope.into();
        let canonical = self
            .find_scope(&scope_id)
            .map(|info| info.id.clone())
            .unwrap_or(scope_id);
        if let Ok(mut guard) = self.scoped_values.write() {
            guard.insert(canonical, value);
        }
        self
    }
}

impl TidySettingsStore for InMemoryTidySettingsStore {
    fn get_effective(&self) -> Result<Option<Value>, String> {
        let guard = self
            .scoped_values
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut merged: Option<Value> = None;
        for scope in &self.scopes {
            if let Some(value) = guard.get(&scope.id) {
                merged = merge_settings_values(merged.as_ref(), Some(value));
            }
        }
        Ok(merged)
    }

    fn patch_default(&self, patch: Value) -> Result<(), String> {
        let default_scope = self.default_scope_id();
        self.patch_in_scope(&default_scope, patch)
    }

    fn scopes(&self) -> Vec<TidySettingsScopeInfo> {
        self.scopes.clone()
    }

    fn get_in_scope(&self, scope: &str) -> Result<Option<Value>, String> {
        let Some(info) = self.find_scope(scope) else {
            return Err(format!("unknown settings scope `{scope}`"));
        };
        let guard = self
            .scoped_values
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard.get(&info.id).cloned())
    }

    fn patch_in_scope(&self, scope: &str, patch: Value) -> Result<(), String> {
        let Some(info) = self.find_scope(scope) else {
            return Err(format!("unknown settings scope `{scope}`"));
        };
        if !info.writable {
            return Err(info
                .unavailable_reason
                .clone()
                .unwrap_or_else(|| format!("settings scope `{}` is read-only", info.label)));
        }
        let mut guard = self
            .scoped_values
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = apply_settings_patch(guard.get(&info.id), patch)?;
        match next {
            None => {
                guard.remove(&info.id);
            }
            Some(value) => {
                guard.insert(info.id.clone(), value);
            }
        }
        Ok(())
    }
}

const PROJECT_TRUST_REQUIRED_MESSAGE: &str =
    "project settings require project trust; run `/trust` and `/reload` first";

/// Standalone file-backed [`TidySettingsStore`] for native `cdylib` plugins.
///
/// Persists global settings to `<agent_dir>/tidy.json` and trusted project overrides
/// to `<cwd>/.pi/tidy.json`.
#[derive(Debug, Clone)]
pub struct FileTidySettingsStore {
    global_path: Option<PathBuf>,
    project_path: Option<PathBuf>,
    project_trusted: bool,
}

impl FileTidySettingsStore {
    pub fn from_env(env: &Environment) -> Option<Self> {
        let agent_dir: Option<PathBuf> = env.metadata("pi-rs.agent-dir").ok().flatten();
        let cwd: Option<PathBuf> = env
            .metadata::<Value>("pi-rs.workspace")
            .ok()
            .flatten()
            .and_then(|value| {
                value
                    .get("executionDir")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
            });
        let project_trusted: bool = env
            .metadata("pi-rs.project-trusted")
            .ok()
            .flatten()
            .unwrap_or(false);
        if agent_dir.is_none() && cwd.is_none() {
            return None;
        }
        Some(Self {
            global_path: agent_dir.map(|dir| dir.join("tidy.json")),
            project_path: cwd.map(|dir| dir.join(".pi").join("tidy.json")),
            project_trusted,
        })
    }

    fn read_json(path: &Path) -> Result<Option<Value>, String> {
        match std::fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str::<Value>(&raw)
                .map(Some)
                .map_err(|error| format!("failed to parse {}: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("failed to read {}: {error}", path.display())),
        }
    }

    fn write_json(path: &Path, value: Option<Value>) -> Result<(), String> {
        match value {
            None => match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(format!("failed to remove {}: {error}", path.display())),
            },
            Some(value) => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|error| {
                        format!("failed to create {}: {error}", parent.display())
                    })?;
                }
                let encoded = serde_json::to_string_pretty(&value)
                    .map_err(|error| format!("failed to encode {}: {error}", path.display()))?;
                std::fs::write(path, format!("{encoded}\n"))
                    .map_err(|error| format!("failed to write {}: {error}", path.display()))
            }
        }
    }
}

impl TidySettingsStore for FileTidySettingsStore {
    fn get_effective(&self) -> Result<Option<Value>, String> {
        let global = match &self.global_path {
            Some(path) => Self::read_json(path)?,
            None => None,
        };
        let project = match (&self.project_path, self.project_trusted) {
            (Some(path), true) => Self::read_json(path)?,
            _ => None,
        };
        Ok(merge_settings_values(global.as_ref(), project.as_ref()))
    }

    fn patch_default(&self, patch: Value) -> Result<(), String> {
        self.patch_in_scope("global", patch)
    }

    fn scopes(&self) -> Vec<TidySettingsScopeInfo> {
        let mut scopes = Vec::new();
        if let Some(path) = &self.global_path {
            scopes.push(
                TidySettingsScopeInfo::writable("global", "global")
                    .with_location(path.display().to_string())
                    .with_default(true),
            );
        }
        if let Some(path) = &self.project_path {
            let scope = if self.project_trusted {
                TidySettingsScopeInfo::writable("project", "project")
            } else {
                TidySettingsScopeInfo::read_only(
                    "project",
                    "project",
                    PROJECT_TRUST_REQUIRED_MESSAGE,
                )
            };
            scopes.push(scope.with_location(path.display().to_string()));
        }
        scopes
    }

    fn get_in_scope(&self, scope: &str) -> Result<Option<Value>, String> {
        match scope.trim().to_ascii_lowercase().as_str() {
            "global" => match &self.global_path {
                Some(path) => Self::read_json(path),
                None => Err("global tidy settings path is unavailable".to_string()),
            },
            "project" => match (&self.project_path, self.project_trusted) {
                (Some(path), true) => Self::read_json(path),
                (Some(_), false) => Ok(None),
                (None, _) => Err("project tidy settings path is unavailable".to_string()),
            },
            _ => Err(format!("unknown settings scope `{scope}`")),
        }
    }

    fn patch_in_scope(&self, scope: &str, patch: Value) -> Result<(), String> {
        let path = match scope.trim().to_ascii_lowercase().as_str() {
            "global" => self
                .global_path
                .as_deref()
                .ok_or_else(|| "global tidy settings path is unavailable".to_string())?,
            "project" => {
                if !self.project_trusted {
                    return Err(PROJECT_TRUST_REQUIRED_MESSAGE.to_string());
                }
                self.project_path
                    .as_deref()
                    .ok_or_else(|| "project tidy settings path is unavailable".to_string())?
            }
            _ => return Err(format!("unknown settings scope `{scope}`")),
        };
        let existing = Self::read_json(path)?;
        let next = apply_settings_patch(existing.as_ref(), patch)?;
        Self::write_json(path, next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn in_memory_tidy_store_patches_merges_and_enforces_read_only_scopes() {
        let store = InMemoryTidySettingsStore::new()
            .with_scopes(vec![
                TidySettingsScopeInfo::writable("global", "global")
                    .with_location("~/.pi/agent/settings.json")
                    .with_default(true),
                TidySettingsScopeInfo::writable("project", "project")
                    .with_location(".pi/settings.json"),
                TidySettingsScopeInfo::read_only(
                    "workspace",
                    "workspace",
                    "workspace settings are read-only",
                ),
            ])
            .with_scoped_value("global", json!({"enabled": true, "style": "rail"}))
            .with_scoped_value("project", json!({"style": "frame"}));

        assert_eq!(
            store.get_effective().unwrap(),
            Some(json!({"enabled": true, "style": "frame"}))
        );
        store
            .patch_in_scope("project", json!({"icons": false, "style": null}))
            .unwrap();
        assert_eq!(
            store.get_in_scope("project").unwrap(),
            Some(json!({"icons": false}))
        );
        assert_eq!(
            store.get_effective().unwrap(),
            Some(json!({"enabled": true, "style": "rail", "icons": false}))
        );

        let err = store
            .patch_in_scope("workspace", json!({"icons": true}))
            .unwrap_err();
        assert!(err.contains("read-only"), "{err}");
    }
}
