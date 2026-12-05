//! Immutable, generation-scoped programmable environment.
//!
//! Mirrors `SessionJournalBackend`'s externalized design: core crates never
//! hardcode filesystem directories, workspaces, agent profile paths, or local
//! trust booleans. Hosts and plugins attach domain environment data through two
//! complementary layers:
//!
//! 1. Serializable JSON `metadata` (`BTreeMap<String, Arc<RawValue>>`) for
//!    cross-boundary transport (native `cdylib` plugins, JS extensions, and
//!    protocol adapters).
//! 2. In-process typed `extensions` (`TypeId -> Arc<dyn Any + Send + Sync>`) for
//!    zero-cost, strongly-typed Rust lookups within the same process.
//!
//! `Environment` carries generation-local runtime host state; it is intentionally
//! separate from durable session-header metadata so transient host values (such
//! as local profile directories or project-trust decisions) are never implicitly
//! persisted into session journals.

use std::any::{Any, TypeId};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, OnceLock};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;

use crate::json::{JsonKind, raw_value_kind};

#[derive(Default)]
struct EnvironmentInner {
    metadata: BTreeMap<String, Arc<RawValue>>,
    extensions: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

/// Immutable, cheap-to-clone generation environment.
#[derive(Clone)]
pub struct Environment {
    inner: Arc<EnvironmentInner>,
}

impl Default for Environment {
    fn default() -> Self {
        Self::empty()
    }
}

impl fmt::Debug for Environment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Environment")
            .field(
                "metadata_keys",
                &self.inner.metadata.keys().collect::<Vec<_>>(),
            )
            .field("extension_count", &self.inner.extensions.len())
            .finish()
    }
}

impl Environment {
    /// Shared empty environment with zero heap allocation after first use.
    pub fn empty() -> Self {
        static EMPTY: OnceLock<Arc<EnvironmentInner>> = OnceLock::new();
        Self {
            inner: Arc::clone(EMPTY.get_or_init(|| Arc::new(EnvironmentInner::default()))),
        }
    }

    pub fn builder() -> EnvironmentBuilder {
        EnvironmentBuilder::default()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.metadata.is_empty() && self.inner.extensions.is_empty()
    }

    /// Reads an in-process typed extension attached to this environment.
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.inner
            .extensions
            .get(&TypeId::of::<T>())
            .and_then(|value| value.downcast_ref::<T>())
    }

    /// Clones a shared handle to an in-process typed extension.
    pub fn get_arc<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        self.inner
            .extensions
            .get(&TypeId::of::<T>())
            .cloned()
            .and_then(|value| Arc::downcast::<T>(value).ok())
    }

    /// Reads a raw JSON metadata entry by key.
    pub fn metadata_raw(&self, key: &str) -> Option<&Arc<RawValue>> {
        self.inner.metadata.get(key)
    }

    /// Decodes a JSON metadata entry by key.
    pub fn metadata<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, serde_json::Error> {
        let Some(raw) = self.inner.metadata.get(key) else {
            return Ok(None);
        };
        serde_json::from_str(raw.get()).map(Some)
    }

    /// Iterates over all JSON metadata entries in deterministic key order.
    pub fn metadata_entries(&self) -> impl Iterator<Item = (&str, &Arc<RawValue>)> {
        self.inner
            .metadata
            .iter()
            .map(|(key, value)| (key.as_str(), value))
    }

    /// Starts a copy-on-write builder seeded from this environment.
    pub fn to_builder(&self) -> EnvironmentBuilder {
        EnvironmentBuilder {
            metadata: self.inner.metadata.clone(),
            extensions: self.inner.extensions.clone(),
        }
    }

    /// Returns a cloned environment with an additional or replaced typed extension.
    pub fn with_extension<T: Send + Sync + 'static>(&self, value: T) -> Self {
        self.to_builder().extension(value).build()
    }

    /// Returns a cloned environment with an additional or replaced raw metadata entry.
    pub fn with_metadata_raw(&self, key: impl Into<String>, value: Arc<RawValue>) -> Self {
        self.to_builder().metadata_raw(key, value).build()
    }

    /// Returns a cloned environment with an additional or replaced serialized metadata entry.
    pub fn with_metadata<T: Serialize>(
        &self,
        key: impl Into<String>,
        value: &T,
    ) -> Result<Self, serde_json::Error> {
        Ok(self.to_builder().metadata(key, value)?.build())
    }
}

/// Builder for constructing an immutable [`Environment`].
#[derive(Default)]
pub struct EnvironmentBuilder {
    metadata: BTreeMap<String, Arc<RawValue>>,
    extensions: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl fmt::Debug for EnvironmentBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnvironmentBuilder")
            .field("metadata_keys", &self.metadata.keys().collect::<Vec<_>>())
            .field("extension_count", &self.extensions.len())
            .finish()
    }
}

impl EnvironmentBuilder {
    pub fn metadata_raw(mut self, key: impl Into<String>, value: Arc<RawValue>) -> Self {
        self.metadata.insert(key.into(), value);
        self
    }

    pub fn metadata<T: Serialize>(
        mut self,
        key: impl Into<String>,
        value: &T,
    ) -> Result<Self, serde_json::Error> {
        let raw = serde_json::value::to_raw_value(value)?;
        self.metadata.insert(key.into(), Arc::from(raw));
        Ok(self)
    }

    /// Merges top-level entries from a serialized JSON object into metadata.
    pub fn metadata_object(mut self, raw: &RawValue) -> Result<Self, serde_json::Error> {
        if raw_value_kind(raw) != JsonKind::Object {
            return Err(serde::de::Error::custom(
                "environment metadata object must be a JSON object",
            ));
        }
        let entries: BTreeMap<String, Box<RawValue>> = serde_json::from_str(raw.get())?;
        for (key, value) in entries {
            self.metadata.insert(key, Arc::from(value));
        }
        Ok(self)
    }

    pub fn remove_metadata(mut self, key: &str) -> Self {
        self.metadata.remove(key);
        self
    }

    pub fn extension<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        self.extensions.insert(TypeId::of::<T>(), Arc::new(value));
        self
    }

    pub fn extension_arc<T: Send + Sync + 'static>(mut self, value: Arc<T>) -> Self {
        self.extensions.insert(TypeId::of::<T>(), value);
        self
    }

    pub fn build(self) -> Environment {
        if self.metadata.is_empty() && self.extensions.is_empty() {
            return Environment::empty();
        }
        Environment {
            inner: Arc::new(EnvironmentInner {
                metadata: self.metadata,
                extensions: self.extensions,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    struct Tenant(&'static str);

    #[test]
    fn empty_environment_has_no_metadata_or_extensions() {
        let env = Environment::empty();
        assert!(env.is_empty());
        assert!(env.get::<Tenant>().is_none());
        assert!(env.metadata_raw("tenant").is_none());
        assert_eq!(env.metadata::<String>("tenant").unwrap(), None);
    }

    #[test]
    fn builder_attaches_typed_extensions_and_json_metadata() {
        let env = Environment::builder()
            .extension(Tenant("acme"))
            .metadata("tenant.id", &"acme")
            .unwrap()
            .metadata("tenant.tier", &2u32)
            .unwrap()
            .build();
        assert!(!env.is_empty());
        assert_eq!(env.get::<Tenant>(), Some(&Tenant("acme")));
        assert_eq!(env.get_arc::<Tenant>().as_deref(), Some(&Tenant("acme")));
        assert_eq!(
            env.metadata::<String>("tenant.id").unwrap().as_deref(),
            Some("acme")
        );
        assert_eq!(env.metadata::<u32>("tenant.tier").unwrap(), Some(2));

        let updated = env.with_extension(Tenant("beta"));
        assert_eq!(env.get::<Tenant>(), Some(&Tenant("acme")));
        assert_eq!(updated.get::<Tenant>(), Some(&Tenant("beta")));
        assert_eq!(
            updated.metadata::<String>("tenant.id").unwrap().as_deref(),
            Some("acme")
        );
    }

    #[test]
    fn metadata_object_merges_entries_and_rejects_non_objects() {
        let raw = serde_json::value::to_raw_value(&serde_json::json!({
            "a": 1,
            "b": "two"
        }))
        .unwrap();
        let env = Environment::builder()
            .metadata_object(&raw)
            .unwrap()
            .build();
        assert_eq!(env.metadata::<i64>("a").unwrap(), Some(1));
        assert_eq!(env.metadata::<String>("b").unwrap().as_deref(), Some("two"));

        let array = serde_json::value::to_raw_value(&serde_json::json!([1, 2])).unwrap();
        assert!(Environment::builder().metadata_object(&array).is_err());
    }
}
