//! Compatibility re-exports for the session-history import owner.
//!
//! The first-party `/import` command remains in this plugin, while format
//! inspection, v1-v3 migration, staged ownership, and v4 validation live in
//! `pi-session` so normal resume and explicit import share one codec.

use std::path::Path;

pub use pi_session::{
    LegacySessionImportReport, SessionFileFormat, StagedSessionImport, import_session_file,
    inspect_session_file, stage_session_import,
};

pub fn validate_session_import(path: &Path) -> Result<(), String> {
    inspect_session_file(path)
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
        &self.0.report().destination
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
