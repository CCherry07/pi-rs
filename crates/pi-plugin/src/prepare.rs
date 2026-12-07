use std::fmt;
use std::sync::Arc;

use crate::{NoopPluginSettingsStore, PluginSettingsStore};

/// Host-supplied environment for preparing an unpublished plugin instance.
///
/// Constructing this context performs no discovery or filesystem operations.
/// Domain hosts attach their own typed extensions and serializable metadata
/// onto [`crate::Environment`], and may expose a scoped [`PluginSettingsStore`]
/// directly or via [`crate::PluginSettingsHandle`] on the environment.
#[derive(Clone)]
pub struct PrepareContext {
    environment: crate::Environment,
    settings: Arc<dyn PluginSettingsStore>,
}

impl Default for PrepareContext {
    fn default() -> Self {
        Self {
            environment: crate::Environment::default(),
            settings: Arc::new(NoopPluginSettingsStore),
        }
    }
}

impl fmt::Debug for PrepareContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PrepareContext")
            .field("environment", &self.environment)
            .finish_non_exhaustive()
    }
}

impl PrepareContext {
    pub fn new(environment: crate::Environment) -> Self {
        let settings = crate::settings::settings_from_env(&environment);
        Self {
            environment,
            settings,
        }
    }

    pub fn with_settings(mut self, settings: Arc<dyn PluginSettingsStore>) -> Self {
        self.settings = settings;
        self
    }

    pub fn env(&self) -> &crate::Environment {
        &self.environment
    }

    pub fn settings(&self) -> &dyn PluginSettingsStore {
        self.settings.as_ref()
    }

    pub fn settings_arc(&self) -> Arc<dyn PluginSettingsStore> {
        Arc::clone(&self.settings)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    #[error("invalid plugin options: {0}")]
    InvalidOptions(String),
    #[error("plugin initialization failed: {0}")]
    Initialization(String),
}

pub type PrepareResult<T> = Result<T, PrepareError>;

impl PrepareError {
    pub fn initialization(message: impl Into<String>) -> Self {
        Self::Initialization(message.into())
    }
}
