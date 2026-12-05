//! Staged product activation transaction and native package reconciliation.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use pi::providers::catalog::{
    DynamicProviderCandidate, DynamicProviderOverlay, DynamicProviderPreparation,
};
use pi::session::{LiveRuntimeScopeId, SessionError, SessionGenerationActivation};
use pi_plugin_manager::install::{
    InstallScope, PluginManager, PluginManagerOptions, PreparedPluginReconcile,
};
use pi_plugin_mcp_session::{DynamicMcpCandidate, DynamicMcpPreparation};

/// Tracks each live session scope's last committed `defaultTools` base
/// selection so `/reload` can activate newly added base tools without mutating
/// state during failed generation preparations or leaking across closed sessions.
#[derive(Clone, Default)]
pub(super) struct BaseToolSelectionScopes {
    scopes: Arc<Mutex<HashMap<LiveRuntimeScopeId, BaseToolScopeState>>>,
}

#[derive(Default)]
struct BaseToolScopeState {
    committed: Option<Option<Vec<String>>>,
    leases: usize,
}

pub(super) struct ScopedBaseToolLease {
    scopes: BaseToolSelectionScopes,
    scope: LiveRuntimeScopeId,
}

impl Drop for ScopedBaseToolLease {
    fn drop(&mut self) {
        self.scopes.release(self.scope);
    }
}

pub(super) struct BaseToolSelectionCandidate {
    scopes: BaseToolSelectionScopes,
    scope: LiveRuntimeScopeId,
    previous: Option<Option<Vec<String>>>,
    next: Option<Vec<String>>,
    _lease: ScopedBaseToolLease,
}

impl BaseToolSelectionCandidate {
    pub(super) fn added_on_reload(&self, reloading: bool) -> Vec<String> {
        if !reloading {
            return Vec::new();
        }
        let (Some(Some(previous)), Some(next)) = (&self.previous, &self.next) else {
            return Vec::new();
        };
        let previous_set: HashSet<&str> = previous.iter().map(String::as_str).collect();
        next.iter()
            .filter(|name| !previous_set.contains(name.as_str()))
            .cloned()
            .collect()
    }

    pub(super) fn commit(self) {
        self.scopes.commit(self.scope, self.next.clone());
    }
}

impl BaseToolSelectionScopes {
    pub(super) fn lease(&self, scope: LiveRuntimeScopeId) -> ScopedBaseToolLease {
        let mut scopes = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        scopes.entry(scope).or_default().leases += 1;
        ScopedBaseToolLease {
            scopes: self.clone(),
            scope,
        }
    }

    pub(super) fn candidate(
        &self,
        scope: LiveRuntimeScopeId,
        resolved_base_tools: Option<Vec<String>>,
    ) -> BaseToolSelectionCandidate {
        let lease = self.lease(scope);
        let previous = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&scope)
            .and_then(|state| state.committed.clone());
        BaseToolSelectionCandidate {
            scopes: self.clone(),
            scope,
            previous,
            next: resolved_base_tools,
            _lease: lease,
        }
    }

    fn commit(&self, scope: LiveRuntimeScopeId, next: Option<Vec<String>>) {
        let mut scopes = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = scopes.get_mut(&scope) {
            state.committed = Some(next);
        }
    }

    fn release(&self, scope: LiveRuntimeScopeId) {
        let mut scopes = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(state) = scopes.get_mut(&scope) else {
            return;
        };
        state.leases = state.leases.saturating_sub(1);
        if state.leases == 0 {
            scopes.remove(&scope);
        }
    }
}

/// Generation-external product state staged while a complete session
/// generation is prepared. The contained package reconciliations roll back on
/// drop; provider mutations remain pending only when this candidate commits.
pub(super) struct PreparedProductActivation {
    pub dynamic_providers: DynamicProviderOverlay,
    pub dynamic_provider_candidate: Option<DynamicProviderCandidate>,
    pub dynamic_provider_preparation: DynamicProviderPreparation,
    pub dynamic_mcp_candidate: Option<DynamicMcpCandidate>,
    pub dynamic_mcp_preparation: DynamicMcpPreparation,
    pub base_tool_candidate: BaseToolSelectionCandidate,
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
            base_tool_candidate,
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
        base_tool_candidate.commit();
    }

    fn rollback(self: Box<Self>, error: SessionError) -> SessionError {
        let Self {
            dynamic_providers,
            dynamic_provider_candidate,
            dynamic_provider_preparation: _dynamic_provider_preparation,
            dynamic_mcp_candidate,
            dynamic_mcp_preparation: _dynamic_mcp_preparation,
            base_tool_candidate: _base_tool_candidate,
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
