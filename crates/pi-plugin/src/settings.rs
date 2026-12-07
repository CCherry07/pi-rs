use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use serde_json::{Map, Value};

use crate::{CoreError, Result};

/// Metadata describing one settings scope exposed by a [`PluginSettingsStore`].
///
/// Scopes are ordered from lowest precedence (index 0, typically user/global defaults) to highest
/// precedence (later scopes override earlier ones in the effective merged namespace).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSettingsScopeInfo {
    /// Stable, case-insensitive scope identifier accepted by commands and store APIs
    /// (for example `"global"` or `"project"`).
    pub id: String,
    /// Human-readable display label (for example `"global"` or `"project"`).
    pub label: String,
    /// Optional human-readable storage location shown in UI footers and notices
    /// (for example `"~/.pi/agent/settings.json"` or `".pi/settings.json"`).
    pub location: Option<String>,
    /// Whether this scope currently accepts writes.
    pub writable: bool,
    /// Human-readable explanation when `writable` is `false`.
    pub unavailable_reason: Option<String>,
    /// Whether this scope is the host's default write scope when no higher-precedence
    /// writable scope already defines the namespace.
    pub is_default: bool,
}

impl PluginSettingsScopeInfo {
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

/// Deep-merges two JSON settings namespace values (`base < overlay`), matching Pi's settings
/// layering rules where JSON objects merge recursively and non-object overlays replace `base`.
pub fn merge_settings_values(base: Option<&Value>, overlay: Option<&Value>) -> Option<Value> {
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

/// Applies one sparse namespace patch onto an optional base namespace value.
///
/// - When `patch` is `Value::Null`, removes the namespace (`Ok(None)`).
/// - When `patch` is a JSON object, inserts/replaces non-null keys and removes keys whose patch
///   value is `Value::Null`.
/// - Any other JSON value replaces the namespace verbatim.
pub fn apply_namespace_patch(
    base: Option<&Value>,
    patch: Value,
    namespace: &str,
) -> Result<Option<Value>> {
    match patch {
        Value::Null => Ok(None),
        Value::Object(incoming) => {
            let mut existing = match base {
                None => Map::new(),
                Some(Value::Object(obj)) => obj.clone(),
                Some(_) => {
                    return Err(CoreError::Settings(format!(
                        "settings namespace `{namespace}` is not a JSON object"
                    )));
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

/// Host-provided scoped JSON settings namespace store.
///
/// [`Self::get_namespace`] returns the generation's effective merged JSON value across all active
/// scopes (lowest to highest precedence), while [`Self::patch_namespace`] atomically updates the
/// host's default writable scope under the top-level `namespace` key.
///
/// Hosts that expose multiple scopes (such as user defaults and a higher-precedence local scope)
/// override [`Self::scopes`], [`Self::get_namespace_in_scope`], and
/// [`Self::patch_namespace_in_scope`] so plugins can inspect per-scope raw values, detect
/// higher-precedence overrides, and write targeted patches without depending on host-specific
/// domain types.
///
/// Within a JSON object patch, setting a key to `Value::Null` removes that key from the persisted
/// namespace object; passing `Value::Null` as the patch removes the namespace key itself.
pub trait PluginSettingsStore: Send + Sync {
    fn get_namespace(&self, namespace: &str) -> Result<Option<Value>>;
    fn patch_namespace(&self, namespace: &str, patch: Value) -> Result<()>;

    /// Lists the layered settings scopes exposed by this host, ordered from lowest precedence
    /// to highest precedence.
    fn scopes(&self) -> Vec<PluginSettingsScopeInfo> {
        vec![PluginSettingsScopeInfo::writable("default", "default").with_default(true)]
    }

    /// Reads the raw JSON value stored directly in one named scope without merging lower scopes.
    fn get_namespace_in_scope(&self, scope: &str, namespace: &str) -> Result<Option<Value>> {
        let scopes = self.scopes();
        if scopes.len() == 1 && scopes[0].id.eq_ignore_ascii_case(scope) {
            self.get_namespace(namespace)
        } else {
            Err(CoreError::Settings(format!(
                "unknown settings scope `{scope}`"
            )))
        }
    }

    /// Atomically patches one plugin's top-level namespace in the named scope.
    fn patch_namespace_in_scope(&self, scope: &str, namespace: &str, patch: Value) -> Result<()> {
        let scopes = self.scopes();
        if scopes.len() == 1 && scopes[0].id.eq_ignore_ascii_case(scope) {
            self.patch_namespace(namespace, patch)
        } else {
            Err(CoreError::Settings(format!(
                "unknown settings scope `{scope}`"
            )))
        }
    }
}

/// Typed extension attached to [`crate::Environment`] by hosts so [`crate::PrepareContext`]
/// and [`crate::CommandContext`] automatically pick up the active [`PluginSettingsStore`].
#[derive(Clone)]
pub struct PluginSettingsHandle(Arc<dyn PluginSettingsStore>);

impl PluginSettingsHandle {
    pub fn new(store: Arc<dyn PluginSettingsStore>) -> Self {
        Self(store)
    }

    pub fn store(&self) -> Arc<dyn PluginSettingsStore> {
        Arc::clone(&self.0)
    }
}

/// Default no-op settings store used when no persistent settings host is attached.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopPluginSettingsStore;

impl PluginSettingsStore for NoopPluginSettingsStore {
    fn get_namespace(&self, _namespace: &str) -> Result<Option<Value>> {
        Ok(None)
    }

    fn patch_namespace(&self, _namespace: &str, _patch: Value) -> Result<()> {
        Ok(())
    }
}

/// Thread-safe in-memory [`PluginSettingsStore`] for unit and integration tests.
///
/// Defaults to a single writable `"default"` scope and supports layered multi-scope setups via
/// [`Self::with_scopes`] and [`Self::with_scoped_namespace`].
#[derive(Debug)]
pub struct InMemoryPluginSettingsStore {
    scopes: Vec<PluginSettingsScopeInfo>,
    scoped_namespaces: RwLock<BTreeMap<String, BTreeMap<String, Value>>>,
}

impl Default for InMemoryPluginSettingsStore {
    fn default() -> Self {
        Self {
            scopes: vec![
                PluginSettingsScopeInfo::writable("default", "default").with_default(true),
            ],
            scoped_namespaces: RwLock::new(BTreeMap::new()),
        }
    }
}

impl InMemoryPluginSettingsStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures an explicit list of layered scopes (ordered lowest to highest precedence).
    pub fn with_scopes(mut self, scopes: Vec<PluginSettingsScopeInfo>) -> Self {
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

    fn find_scope(&self, scope: &str) -> Option<&PluginSettingsScopeInfo> {
        self.scopes
            .iter()
            .find(|candidate| candidate.id.eq_ignore_ascii_case(scope))
    }

    pub fn with_namespace(self, namespace: impl Into<String>, value: Value) -> Self {
        let default_scope = self.default_scope_id();
        self.with_scoped_namespace(default_scope, namespace, value)
    }

    pub fn with_scoped_namespace(
        self,
        scope: impl Into<String>,
        namespace: impl Into<String>,
        value: Value,
    ) -> Self {
        let scope_id = scope.into();
        let canonical = self
            .find_scope(&scope_id)
            .map(|info| info.id.clone())
            .unwrap_or(scope_id);
        if let Ok(mut guard) = self.scoped_namespaces.write() {
            guard
                .entry(canonical)
                .or_default()
                .insert(namespace.into(), value);
        }
        self
    }
}

impl PluginSettingsStore for InMemoryPluginSettingsStore {
    fn get_namespace(&self, namespace: &str) -> Result<Option<Value>> {
        let guard = self
            .scoped_namespaces
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut merged: Option<Value> = None;
        for scope in &self.scopes {
            if let Some(value) = guard.get(&scope.id).and_then(|ns| ns.get(namespace)) {
                merged = merge_settings_values(merged.as_ref(), Some(value));
            }
        }
        Ok(merged)
    }

    fn patch_namespace(&self, namespace: &str, patch: Value) -> Result<()> {
        let default_scope = self.default_scope_id();
        self.patch_namespace_in_scope(&default_scope, namespace, patch)
    }

    fn scopes(&self) -> Vec<PluginSettingsScopeInfo> {
        self.scopes.clone()
    }

    fn get_namespace_in_scope(&self, scope: &str, namespace: &str) -> Result<Option<Value>> {
        let Some(info) = self.find_scope(scope) else {
            return Err(CoreError::Settings(format!(
                "unknown settings scope `{scope}`"
            )));
        };
        let guard = self
            .scoped_namespaces
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .get(&info.id)
            .and_then(|entries| entries.get(namespace))
            .cloned())
    }

    fn patch_namespace_in_scope(&self, scope: &str, namespace: &str, patch: Value) -> Result<()> {
        if namespace.trim().is_empty() {
            return Err(CoreError::Settings(
                "plugin settings namespace must not be empty".to_string(),
            ));
        }
        let Some(info) = self.find_scope(scope) else {
            return Err(CoreError::Settings(format!(
                "unknown settings scope `{scope}`"
            )));
        };
        if !info.writable {
            return Err(CoreError::Settings(
                info.unavailable_reason
                    .clone()
                    .unwrap_or_else(|| format!("settings scope `{}` is read-only", info.label)),
            ));
        }
        let mut guard = self
            .scoped_namespaces
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entries = guard.entry(info.id.clone()).or_default();
        let next = apply_namespace_patch(entries.get(namespace), patch, namespace)?;
        match next {
            None => {
                entries.remove(namespace);
            }
            Some(value) => {
                entries.insert(namespace.to_string(), value);
            }
        }
        Ok(())
    }
}

pub(crate) fn settings_from_env(env: &crate::Environment) -> Arc<dyn PluginSettingsStore> {
    env.get::<PluginSettingsHandle>()
        .map(PluginSettingsHandle::store)
        .unwrap_or_else(|| Arc::new(NoopPluginSettingsStore))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn in_memory_store_patches_and_removes_null_keys() {
        let store = InMemoryPluginSettingsStore::new()
            .with_namespace("tidy", json!({"enabled": true, "style": "box"}));
        store
            .patch_namespace(
                "tidy",
                json!({"style": "minimal", "userMessageStyle": "box", "enabled": null}),
            )
            .unwrap();
        assert_eq!(
            store.get_namespace("tidy").unwrap(),
            Some(json!({"style": "minimal", "userMessageStyle": "box"}))
        );
        store.patch_namespace("tidy", Value::Null).unwrap();
        assert_eq!(store.get_namespace("tidy").unwrap(), None);
    }

    #[test]
    fn in_memory_store_supports_layered_scopes_and_read_only_enforcement() {
        let store = InMemoryPluginSettingsStore::new()
            .with_scopes(vec![
                PluginSettingsScopeInfo::writable("global", "global")
                    .with_location("~/.pi/agent/settings.json")
                    .with_default(true),
                PluginSettingsScopeInfo::writable("project", "project")
                    .with_location(".pi/settings.json"),
                PluginSettingsScopeInfo::read_only(
                    "workspace",
                    "workspace",
                    "workspace settings are read-only",
                ),
            ])
            .with_scoped_namespace("global", "tidy", json!({"enabled": true, "style": "rail"}))
            .with_scoped_namespace("project", "tidy", json!({"style": "frame"}));

        assert_eq!(
            store.get_namespace("tidy").unwrap(),
            Some(json!({"enabled": true, "style": "frame"}))
        );
        assert_eq!(
            store.get_namespace_in_scope("global", "tidy").unwrap(),
            Some(json!({"enabled": true, "style": "rail"}))
        );
        assert_eq!(
            store.get_namespace_in_scope("project", "tidy").unwrap(),
            Some(json!({"style": "frame"}))
        );

        store
            .patch_namespace_in_scope("project", "tidy", json!({"icons": false}))
            .unwrap();
        assert_eq!(
            store.get_namespace_in_scope("project", "tidy").unwrap(),
            Some(json!({"style": "frame", "icons": false}))
        );
        assert_eq!(
            store.get_namespace_in_scope("global", "tidy").unwrap(),
            Some(json!({"enabled": true, "style": "rail"}))
        );

        let err = store
            .patch_namespace_in_scope("workspace", "tidy", json!({"icons": true}))
            .unwrap_err();
        assert!(err.to_string().contains("read-only"), "{err}");
    }

    #[test]
    fn settings_handle_propagates_through_environment() {
        let store: Arc<dyn PluginSettingsStore> = Arc::new(
            InMemoryPluginSettingsStore::new().with_namespace("demo", json!({"count": 3})),
        );
        let env = crate::Environment::empty().with_extension(PluginSettingsHandle::new(store));
        let prepare = crate::PrepareContext::new(env.clone());
        assert_eq!(
            prepare.settings().get_namespace("demo").unwrap(),
            Some(json!({"count": 3}))
        );
        let (_handle, signal) = crate::AbortHandle::new();
        let cmd = crate::CommandContext::standalone(signal).with_env(env);
        assert_eq!(
            cmd.settings().get_namespace("demo").unwrap(),
            Some(json!({"count": 3}))
        );
    }
}
