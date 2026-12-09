use std::sync::Arc;

use super::super::capabilities::{
    ContextParts, ModelsContext, PluginContextHandle, SessionContext, UiContext,
};
use super::super::diagnostics::PluginDiagnosticSink;
use crate::{AbortSignal, PluginId, RegistriesBuilder, Result, RunId};

#[derive(Clone)]
pub struct AgentPluginContext {
    pub(super) plugin_id: PluginId,
    pub(super) run_id: RunId,
    pub(super) env: crate::Environment,
    pub(super) abort_signal: AbortSignal,
    pub session: SessionContext,
    pub models: ModelsContext,
    pub ui: UiContext,
    pub(super) diagnostics: PluginDiagnosticSink,
}

impl AgentPluginContext {
    pub fn report_hook_failure(
        &self,
        hook: &'static str,
        error: &super::super::diagnostics::PluginError,
    ) {
        self.diagnostics
            .record_failure(self.plugin_id.clone(), hook, None, error);
    }

    #[doc(hidden)]
    pub fn unavailable_for_testing(
        plugin_id: PluginId,
        run_id: RunId,
        abort_signal: AbortSignal,
    ) -> Self {
        let context = ContextParts::unavailable();
        Self {
            plugin_id,
            run_id,
            env: context.env().clone(),
            abort_signal,
            session: context.session,
            models: context.models,
            ui: context.ui,
            diagnostics: PluginDiagnosticSink::default(),
        }
    }

    pub fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }

    pub fn run_id(&self) -> &RunId {
        &self.run_id
    }

    pub fn env(&self) -> &crate::Environment {
        &self.env
    }

    pub fn with_env(mut self, env: crate::Environment) -> Self {
        self.env = env;
        self
    }

    pub fn signal(&self) -> &AbortSignal {
        &self.abort_signal
    }

    pub fn report_hook_error(&self, hook: &'static str, message: impl Into<String>) {
        self.diagnostics
            .record(self.plugin_id.clone(), hook, None, message);
    }

    #[doc(hidden)]
    pub fn plugin_context_handle(&self) -> PluginContextHandle {
        self.session.handle_for_adapter()
    }

    /// Rebinds adapter-owned metadata while retaining the generation-scoped
    /// capabilities and diagnostic sink.
    #[doc(hidden)]
    pub fn for_adapter_plugin(&self, plugin_id: PluginId) -> Self {
        let mut context = self.clone();
        context.plugin_id = plugin_id;
        context
    }

    #[doc(hidden)]
    pub fn with_diagnostic_source(mut self, source_path: Option<String>) -> Self {
        self.diagnostics = self.diagnostics.with_source(source_path);
        self
    }
}

#[derive(Clone)]
pub struct InputContext {
    pub(super) plugin_id: PluginId,
    pub(super) env: crate::Environment,
    pub(super) abort_signal: AbortSignal,
    pub session: SessionContext,
    pub models: ModelsContext,
    pub ui: UiContext,
    pub(super) diagnostics: PluginDiagnosticSink,
}

impl InputContext {
    pub fn report_hook_failure(
        &self,
        hook: &'static str,
        error: &super::super::diagnostics::PluginError,
    ) {
        self.diagnostics
            .record_failure(self.plugin_id.clone(), hook, None, error);
    }

    pub fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }

    pub fn env(&self) -> &crate::Environment {
        &self.env
    }

    pub fn with_env(mut self, env: crate::Environment) -> Self {
        self.env = env;
        self
    }

    pub fn signal(&self) -> &AbortSignal {
        &self.abort_signal
    }

    pub fn report_hook_error(&self, hook: &'static str, message: impl Into<String>) {
        self.diagnostics
            .record(self.plugin_id.clone(), hook, None, message);
    }

    /// Rebinds adapter-owned metadata while retaining generation capabilities.
    #[doc(hidden)]
    pub fn for_adapter_plugin(&self, plugin_id: PluginId) -> Self {
        let mut context = self.clone();
        context.plugin_id = plugin_id;
        context
    }

    #[doc(hidden)]
    pub fn plugin_context_handle(&self) -> PluginContextHandle {
        self.session.handle_for_adapter()
    }

    #[doc(hidden)]
    pub fn with_diagnostic_source(mut self, source_path: Option<String>) -> Self {
        self.diagnostics = self.diagnostics.with_source(source_path);
        self
    }
}

pub struct RegisterContext<'a> {
    owner: PluginId,
    registries: &'a mut RegistriesBuilder,
}

impl<'a> RegisterContext<'a> {
    pub(super) fn new(owner: PluginId, registries: &'a mut RegistriesBuilder) -> Self {
        Self { owner, registries }
    }

    pub fn register_tool(&mut self, tool: Arc<dyn crate::Tool>) -> Result<()> {
        self.registries.register_tool(self.owner.clone(), tool)
    }

    pub fn register_tool_with_discovery(
        &mut self,
        tool: Arc<dyn crate::Tool>,
        discovery: crate::ToolDiscovery,
    ) -> Result<()> {
        self.registries
            .register_tool_with_discovery(self.owner.clone(), tool, discovery)
    }

    /// Registers a tool, replacing any previously registered tool with the same name.
    pub fn register_tool_override(&mut self, tool: Arc<dyn crate::Tool>) {
        self.registries
            .register_tool_override(self.owner.clone(), tool);
    }

    /// Registers a tool and its discovery metadata, replacing any previously registered
    /// tool with the same name.
    pub fn register_tool_with_discovery_override(
        &mut self,
        tool: Arc<dyn crate::Tool>,
        discovery: crate::ToolDiscovery,
    ) {
        self.registries
            .register_tool_with_discovery_override(self.owner.clone(), tool, discovery);
    }

    pub fn register_command(&mut self, command: Arc<dyn crate::Command>) -> Result<()> {
        self.registries
            .register_command(self.owner.clone(), command)
    }

    /// Registers ordered, generation-local argument candidates with their owning command.
    pub fn register_command_with_completions(
        &mut self,
        command: Arc<dyn crate::Command>,
        completions: Vec<crate::UiCompletion>,
    ) -> Result<()> {
        self.registries
            .register_command_with_completions(self.owner.clone(), command, completions)
    }

    /// Registers a generation-local tool presenter middleware (later registrations wrap earlier ones).
    pub fn register_tool_presenter(&mut self, presenter: Arc<dyn crate::ToolPresenter>) {
        self.registries
            .register_tool_presenter(self.owner.clone(), presenter);
    }

    /// Registers a generation-local custom-message presenter middleware (later registrations wrap earlier ones).
    pub fn register_message_presenter(&mut self, presenter: Arc<dyn crate::MessagePresenter>) {
        self.registries
            .register_message_presenter(self.owner.clone(), presenter);
    }
}
