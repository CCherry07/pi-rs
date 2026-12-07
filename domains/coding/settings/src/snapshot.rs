use serde_json::{Map, Value};

use crate::{DefaultProjectTrust, SettingsDiagnostic, SettingsScope, SettingsValues};

/// One immutable settings view used by a runtime generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsSnapshot {
    pub(crate) global: SettingsValues,
    pub(crate) project: SettingsValues,
    pub(crate) workspace: SettingsValues,
    pub(crate) effective: SettingsValues,
    pub(crate) raw_global: Map<String, Value>,
    pub(crate) raw_project: Map<String, Value>,
    pub(crate) raw_workspace: Map<String, Value>,
    pub(crate) raw_effective: Map<String, Value>,
    pub(crate) diagnostics: Vec<SettingsDiagnostic>,
    pub(crate) project_trusted: bool,
}

impl SettingsSnapshot {
    pub fn global(&self) -> &SettingsValues {
        &self.global
    }

    pub fn project(&self) -> &SettingsValues {
        &self.project
    }

    pub fn workspace(&self) -> &SettingsValues {
        &self.workspace
    }

    pub fn effective(&self) -> &SettingsValues {
        &self.effective
    }

    pub fn raw_global(&self) -> &Map<String, Value> {
        &self.raw_global
    }

    pub fn raw_project(&self) -> &Map<String, Value> {
        &self.raw_project
    }

    pub fn raw_workspace(&self) -> &Map<String, Value> {
        &self.raw_workspace
    }

    pub fn raw_effective(&self) -> &Map<String, Value> {
        &self.raw_effective
    }

    /// Reads one plugin's top-level settings namespace from the merged effective document
    /// (`Global < Project < Workspace`).
    pub fn plugin_namespace(&self, namespace: &str) -> Option<&Value> {
        self.raw_effective.get(namespace)
    }

    /// Reads one plugin's raw top-level settings namespace from a specific scope without merging
    /// lower scopes.
    pub fn plugin_namespace_in_scope(
        &self,
        scope: SettingsScope,
        namespace: &str,
    ) -> Option<&Value> {
        match scope {
            SettingsScope::Global => self.raw_global.get(namespace),
            SettingsScope::Project => self.raw_project.get(namespace),
            SettingsScope::Workspace => self.raw_workspace.get(namespace),
        }
    }

    pub fn diagnostics(&self) -> &[SettingsDiagnostic] {
        &self.diagnostics
    }

    pub fn project_trusted(&self) -> bool {
        self.project_trusted
    }

    /// Project settings never influence the default trust policy; user-owned
    /// global or workspace-preset settings may configure it.
    pub fn default_project_trust(&self) -> DefaultProjectTrust {
        self.effective.default_project_trust
    }
}
