//! Read-only queries over a live session, without exposing its mutable owners.

use std::path::Path;
use std::sync::Arc;

use pi_core::{Environment, ModelId, ModelSpec, PluginId, ProviderId, ToolSpec};
use pi_plugin::{CommandSpec, ContextUsage, PluginDiagnostic, ProviderStatus};
use pi_runtime::{PiRuntime, ResourceDiagnostic};

use crate::{
    BranchQuery, EntryQuery, HistoryError, SessionContext, SessionDocument, SessionError,
    SessionHeader, SessionStats, SessionStore, SessionSummary, SharedLaneRecord,
    SharedSessionRecord, build_context_entries, current_session_context_tokens,
};

impl super::AgentSession {
    /// Historical usage for the default projection, with stale checkpoints left unknown.
    /// This differs from both configured live context and the latest request's budget.
    pub(crate) fn context_usage(&self) -> Result<Option<ContextUsage>, HistoryError> {
        let Some(context_window) = self.active_context_window() else {
            return Ok(None);
        };
        let seq = self.store.sequence();
        let cached = self
            .cached_context_tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .filter(|(cached_seq, _)| *cached_seq == seq)
            .map(|(_, tokens)| tokens);
        let tokens = match cached {
            Some(tokens) => tokens,
            None => {
                let branch = self.store.branch_entries()?;
                let context = self.store.context()?;
                let computed = current_session_context_tokens(&branch, &context.messages)?
                    .map(|usage| usage.tokens);
                if self.store.sequence() == seq {
                    *self
                        .cached_context_tokens
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((seq, computed));
                }
                computed
            }
        };
        let percent = tokens.map(|tokens| {
            if context_window == 0 {
                0.0
            } else {
                tokens as f64 / context_window as f64 * 100.0
            }
        });
        Ok(Some(ContextUsage {
            tokens,
            context_window,
            percent,
        }))
    }

    /// Canonical session context before provider conversion, including opaque message extensions.
    pub fn context_messages(&self) -> Result<Vec<crate::AgentMessage>, SessionError> {
        Ok(self
            .store
            .context_with_options(self.context_updates.options())?
            .messages)
    }
}

/// Generation and catalog queries. This view cannot configure or reload the session.
/// Read the current tool selection from `session.snapshot().agent.active_tools`.
///
/// ```compile_fail
/// fn configure(session: &pi_session::AgentSession) {
///     session.catalog().set_active_tools(["read"]);
/// }
/// ```
/// ```compile_fail
/// async fn reload(session: &pi_session::AgentSession) {
///     session.catalog().reload().await;
/// }
/// ```
pub struct SessionCatalog<'a> {
    pub(crate) runtime: &'a PiRuntime,
}

impl<'a> SessionCatalog<'a> {
    pub fn env(&self) -> &'a Environment {
        self.runtime.env()
    }

    pub fn generation(&self) -> u64 {
        self.runtime.generation()
    }

    pub fn execution_origin(&self) -> pi_plugin::SessionExecutionOrigin {
        self.runtime.execution_origin()
    }

    pub fn models(&self) -> Vec<ModelSpec> {
        self.runtime.models()
    }

    pub fn presenters(&self) -> Arc<pi_plugin::PresentationRegistry> {
        self.runtime.presenters()
    }

    pub fn registries(&self) -> Arc<pi_plugin::FrozenRegistries> {
        self.runtime.registries()
    }

    pub fn available_models(&self) -> Vec<ModelSpec> {
        self.runtime.available_models()
    }

    pub fn model(&self, provider: &ProviderId, model: &ModelId) -> Option<ModelSpec> {
        self.runtime.model(provider, model)
    }

    pub fn resolve_model_reference(
        &self,
        provider: &ProviderId,
        reference: &str,
    ) -> Option<ModelSpec> {
        self.runtime.resolve_model_reference(provider, reference)
    }

    pub fn resolve_available_model_reference(
        &self,
        provider: &ProviderId,
        reference: &str,
    ) -> Option<ModelSpec> {
        self.runtime
            .resolve_available_model_reference(provider, reference)
    }

    pub fn provider_statuses(&self) -> Vec<ProviderStatus> {
        self.runtime.provider_statuses()
    }

    pub fn provider_name(&self, provider: &ProviderId) -> Option<String> {
        self.runtime.provider_name(provider)
    }

    pub fn provider_is_available(&self, provider: &ProviderId) -> bool {
        self.runtime.provider_is_available(provider)
    }

    pub fn has_provider(&self, provider: &ProviderId) -> bool {
        self.runtime.has_provider(provider)
    }

    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        self.runtime.tool_specs()
    }

    pub fn tool_infos(&self) -> Vec<pi_plugin::ToolInfo> {
        self.runtime.tool_infos()
    }

    pub fn command_specs(&self) -> Vec<CommandSpec> {
        self.runtime.command_specs()
    }

    pub fn command_completions(&self) -> Vec<pi_plugin::CommandCompletions> {
        self.runtime.command_completions()
    }

    pub fn command_catalog(&self) -> Vec<pi_plugin::CommandCatalogEntry> {
        self.runtime.command_catalog()
    }

    pub fn plugin_order(&self) -> Vec<PluginId> {
        self.runtime.plugin_order()
    }

    pub fn provider_plugin_order(&self) -> Vec<PluginId> {
        self.runtime.provider_plugin_order()
    }

    pub fn plugin_diagnostics(&self) -> Vec<PluginDiagnostic> {
        self.runtime.plugin_diagnostics()
    }

    pub fn resource_diagnostics(&self) -> Vec<ResourceDiagnostic> {
        self.runtime.resource_diagnostics()
    }

    pub fn prompt_options(&self) -> Option<Arc<serde_json::value::RawValue>> {
        self.runtime.prompt_options()
    }

    pub fn resource_options(&self) -> Option<Arc<serde_json::value::RawValue>> {
        self.runtime.resource_options()
    }
}

/// Read-only journal queries. Returned documents and records are snapshots, not write handles.
///
/// ```compile_fail
/// fn append(session: &pi_session::AgentSession, message: pi_core::Message) {
///     session.history().append_message(message);
/// }
/// ```
/// ```compile_fail
/// fn raw_store(session: &pi_session::AgentSession) -> &pi_session::SessionStore {
///     session.store()
/// }
/// ```
/// ```compile_fail
/// fn raw_runtime(session: &pi_session::AgentSession) -> &pi_runtime::PiRuntime {
///     session.runtime()
/// }
/// ```
pub struct SessionHistory<'a> {
    pub(crate) store: &'a SessionStore,
}

impl<'a> SessionHistory<'a> {
    pub fn main_branch_snapshot(&self) -> Result<Vec<crate::SessionMutation>, SessionError> {
        self.store.main_branch_snapshot().map_err(Into::into)
    }

    pub fn id(&self) -> &'a str {
        self.store.id()
    }

    pub fn storage_key(&self) -> Option<&'a str> {
        self.store.storage_key()
    }

    pub fn session_file(&self) -> Option<&'a Path> {
        self.store.session_file()
    }

    pub fn materialized_file_path(&self) -> Option<std::path::PathBuf> {
        self.store.materialized_file_path()
    }

    pub fn header(&self) -> SessionHeader {
        self.store.header()
    }

    pub fn summary(&self) -> Result<SessionSummary, SessionError> {
        self.store.summary().map_err(Into::into)
    }

    pub fn encode_jsonl(&self) -> Result<String, SessionError> {
        self.store.encode_jsonl().map_err(Into::into)
    }

    pub fn is_materialized(&self) -> bool {
        self.store.is_materialized()
    }

    pub fn is_persistent(&self) -> bool {
        self.store.is_persistent()
    }

    pub fn load(&self) -> Result<SessionDocument, SessionError> {
        self.store.load().map_err(Into::into)
    }

    pub fn shared_document(&self) -> Result<Arc<SessionDocument>, SessionError> {
        self.store.shared_document().map_err(Into::into)
    }

    pub fn leaf_id(&self) -> Option<String> {
        self.store.leaf_id()
    }

    pub fn get_entry(&self, id: &str) -> Option<SharedSessionRecord> {
        self.store.get_entry(id)
    }

    pub fn branch_entries(&self) -> Result<Vec<SharedSessionRecord>, SessionError> {
        self.store.branch_entries().map_err(Into::into)
    }

    pub fn find_entries(
        &self,
        query: &EntryQuery,
    ) -> Result<Vec<SharedSessionRecord>, SessionError> {
        self.store.find_entries(query).map_err(Into::into)
    }

    pub fn find_entries_on_branch(
        &self,
        query: &BranchQuery,
    ) -> Result<Vec<SharedSessionRecord>, SessionError> {
        self.store.find_entries_on_branch(query).map_err(Into::into)
    }

    pub fn find_open_operations(
        &self,
        lane: &str,
        limit: Option<usize>,
    ) -> Result<Vec<SharedLaneRecord>, SessionError> {
        self.store
            .find_open_operations(lane, limit)
            .map_err(Into::into)
    }

    /// Default context-bearing records, preserving journal identities and wire extensions.
    /// Runtime-specific transforms and message projectors do not participate in this view.
    pub(crate) fn context_entries(&self) -> Result<Vec<SharedSessionRecord>, HistoryError> {
        let document = self.store.shared_document()?;
        let branch = document.branch()?.into_iter().cloned().collect::<Vec<_>>();
        Ok(build_context_entries(&branch, &Default::default()))
    }

    pub fn context(&self) -> Result<SessionContext, SessionError> {
        self.store.context().map_err(Into::into)
    }

    pub fn name(&self) -> Option<String> {
        self.store.name()
    }

    pub fn stats(&self) -> SessionStats {
        self.store.stats()
    }
}
