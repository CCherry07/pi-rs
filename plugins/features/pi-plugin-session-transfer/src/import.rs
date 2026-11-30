//! Current-format re-exports for the session-history import owner.
//!
//! The first-party `/import` command remains in this plugin, while validation,
//! exact-copy staging, and rollback ownership live in `pi-session`.

use std::path::Path;

pub use pi_session::{StagedSessionImport, stage_session_import};

pub fn validate_session_import(path: &Path) -> Result<(), String> {
    pi_session::SessionStore::read(path)
        .map(|_| ())
        .map_err(|error| format!("unsupported session format in {}: {error}", path.display()))
}

pub(crate) struct PreparedImport(StagedSessionImport);

impl PreparedImport {
    pub(crate) fn new(staged: StagedSessionImport) -> Self {
        Self(staged)
    }
}

impl pi_plugin::PreparedSessionSwitch for PreparedImport {
    fn path(&self) -> &Path {
        self.0.path()
    }

    fn prepared_session_resource(&self) -> &(dyn std::any::Any + Send + Sync) {
        self.0.store()
    }

    fn validate_publication(&self) -> pi_plugin::PluginContextResult<()> {
        self.0
            .validate_publication()
            .map_err(|error| pi_plugin::PluginContextError::Failed(error.to_string()))
    }

    fn commit(self: Box<Self>) {
        self.0.commit();
    }
}
