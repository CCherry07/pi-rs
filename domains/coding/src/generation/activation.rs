//! Staged product activation transaction and native package reconciliation.

use std::path::Path;

use pi::providers::catalog::{
    DynamicProviderCandidate, DynamicProviderOverlay, DynamicProviderPreparation,
};
use pi::session::{SessionError, SessionGenerationActivation};
use pi_plugin_manager::install::{
    InstallScope, PluginManager, PluginManagerOptions, PreparedPluginReconcile,
};
use pi_plugin_mcp_session::{DynamicMcpCandidate, DynamicMcpPreparation};

/// Generation-external product state staged while a complete session
/// generation is prepared. The contained package reconciliations roll back on
/// drop; provider mutations remain pending only when this candidate commits.
pub(super) struct PreparedProductActivation {
    pub dynamic_providers: DynamicProviderOverlay,
    pub dynamic_provider_candidate: Option<DynamicProviderCandidate>,
    pub dynamic_provider_preparation: DynamicProviderPreparation,
    pub dynamic_mcp_candidate: Option<DynamicMcpCandidate>,
    pub dynamic_mcp_preparation: DynamicMcpPreparation,
    pub package_reconciliations: Vec<PreparedPluginReconcile>,
}

impl SessionGenerationActivation for PreparedProductActivation {
    fn commit(self: Box<Self>) {
        let Self {
            dynamic_providers,
            dynamic_provider_candidate,
            mut dynamic_provider_preparation,
            dynamic_mcp_candidate,
            dynamic_mcp_preparation,
            package_reconciliations,
        } = *self;
        for reconciliation in package_reconciliations {
            reconciliation.commit();
        }
        if let Some(candidate) = dynamic_provider_candidate {
            dynamic_providers.commit(candidate);
        }
        dynamic_provider_preparation.finish();
        if let Some(candidate) = dynamic_mcp_candidate {
            candidate.commit();
        }
        dynamic_mcp_preparation.finish();
    }

    fn rollback(self: Box<Self>, error: SessionError) -> SessionError {
        let Self {
            dynamic_providers,
            dynamic_provider_candidate,
            dynamic_provider_preparation: _dynamic_provider_preparation,
            dynamic_mcp_candidate,
            dynamic_mcp_preparation: _dynamic_mcp_preparation,
            package_reconciliations,
        } = *self;
        if let Some(candidate) = &dynamic_provider_candidate {
            dynamic_providers.reject(candidate);
        }
        if let Some(candidate) = dynamic_mcp_candidate {
            candidate.reject();
        }
        let mut rollback_errors = Vec::new();
        for reconciliation in package_reconciliations.into_iter().rev() {
            if let Err(rollback_error) = reconciliation.rollback() {
                rollback_errors.push(rollback_error.to_string());
            }
        }
        if rollback_errors.is_empty() {
            error
        } else {
            SessionError::Runtime(format!(
                "{error}; native package rollback failed: {}",
                rollback_errors.join("; ")
            ))
        }
    }
}

pub(super) async fn prepare_native_packages(
    cwd: &Path,
    agent_dir: &Path,
    project_trusted: bool,
) -> Result<Vec<PreparedPluginReconcile>, SessionError> {
    let mut options = PluginManagerOptions::new(cwd, agent_dir);
    options.registry = std::env::var("PI_PLUGIN_REGISTRY")
        .ok()
        .filter(|registry| !registry.trim().is_empty());
    let manager =
        PluginManager::new(options).map_err(|error| SessionError::Runtime(error.to_string()))?;
    let mut prepared = vec![
        manager
            .prepare_reconcile(InstallScope::Global)
            .await
            .map_err(|error| SessionError::Runtime(error.to_string()))?,
    ];
    if project_trusted {
        prepared.push(
            manager
                .prepare_reconcile(InstallScope::Project)
                .await
                .map_err(|error| SessionError::Runtime(error.to_string()))?,
        );
    }
    Ok(prepared)
}
