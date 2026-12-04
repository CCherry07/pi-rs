//! Live runtime MCP supervisor cache and weak session tool-selection reader.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A generation-local, weak live selection reader for MCP startup activation. Binding
/// happens before session hooks, so an earlier hook's explicit deselection wins. Retained
/// executable plugins can retain this reader, but never the session or its freshness lease.
#[derive(Clone, Default)]
pub(crate) struct McpToolSelectionBinding {
    session: Arc<Mutex<std::sync::Weak<pi_session::AgentSession>>>,
}

impl McpToolSelectionBinding {
    pub(crate) fn bind(&self, session: &Arc<pi_session::AgentSession>) {
        *self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(session);
    }

    pub(crate) fn reader(&self) -> Arc<dyn Fn() -> Result<Vec<String>, String> + Send + Sync> {
        let binding = self.clone();
        Arc::new(move || {
            let session = binding
                .session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .upgrade()
                .ok_or("MCP tool selection is not bound to a live session")?;
            session
                .desired_active_tools()
                .map_err(|error| error.to_string())
        })
    }
}

/// The key identifies a live runtime, never a persisted session path. Two managers may open
/// the same path through one factory; neither may borrow the other's transports or credentials.
#[derive(Clone, Default)]
pub(crate) struct McpSessionCache {
    entries: Arc<
        Mutex<
            HashMap<pi_session::LiveRuntimeScopeId, Vec<pi_plugin_mcp::WeakMcpGenerationReadiness>>,
        >,
    >,
}

impl McpSessionCache {
    pub(crate) fn owner(
        &self,
        scope: pi_session::LiveRuntimeScopeId,
    ) -> pi_plugin_mcp::McpSupervisor {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.retain(|_, generations| {
            generations.retain(|generation| !generation.is_retired());
            !generations.is_empty()
        });
        entries
            .get(&scope)
            .and_then(|generations| {
                generations
                    .iter()
                    .find_map(|generation| generation.active_supervisor())
            })
            .unwrap_or_default()
    }

    pub(crate) fn stage(
        &self,
        scope: pi_session::LiveRuntimeScopeId,
        generation: pi_plugin_mcp::WeakMcpGenerationReadiness,
    ) {
        // Do not replace the current weak lease with an uncommitted candidate. If preparation
        // fails later, the prior published owner is still available for the next reload.
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(scope)
            .or_default()
            .push(generation);
    }
}
