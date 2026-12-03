use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::boundary::*;
use super::diagnostics::{PluginDiagnostic, PluginDiagnosticSink, PluginError};
use super::session::*;

use super::capabilities::{
    CommandContextParts, ContextParts, ModelsContext, PluginContextEpoch, PluginContextHandle,
    SessionContext, UiContext,
};
use crate::{
    AbortSignal, AssistantMessage, AssistantStream, ContentBlock, CoreError, Message, ModelId,
    PluginId, ProviderId, RegistriesBuilder, Result, RunId, StreamEvent, ToolCall, ToolCallId,
    ToolResult, ToolResultMessage, Usage,
};

#[derive(Clone)]
pub struct AgentPluginContext {
    plugin_id: PluginId,
    run_id: RunId,
    workspace: crate::WorkspaceSnapshot,
    abort_signal: AbortSignal,
    pub session: SessionContext,
    pub models: ModelsContext,
    pub ui: UiContext,
    diagnostics: PluginDiagnosticSink,
}

impl AgentPluginContext {
    pub fn report_hook_failure(&self, hook: &'static str, error: &super::diagnostics::PluginError) {
        self.diagnostics
            .record_failure(self.plugin_id.clone(), hook, None, error);
    }

    #[doc(hidden)]
    pub fn unavailable_for_testing(
        plugin_id: PluginId,
        run_id: RunId,
        cwd: PathBuf,
        abort_signal: AbortSignal,
    ) -> Self {
        let context = ContextParts::unavailable();
        Self {
            plugin_id,
            run_id,
            workspace: context.workspace_or_cwd(&cwd),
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

    pub fn workspace(&self) -> &crate::WorkspaceSnapshot {
        &self.workspace
    }

    pub fn cwd(&self) -> &std::path::Path {
        self.workspace.cwd()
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
    plugin_id: PluginId,
    workspace: crate::WorkspaceSnapshot,
    abort_signal: AbortSignal,
    pub session: SessionContext,
    pub models: ModelsContext,
    pub ui: UiContext,
    diagnostics: PluginDiagnosticSink,
}

impl InputContext {
    pub fn report_hook_failure(&self, hook: &'static str, error: &super::diagnostics::PluginError) {
        self.diagnostics
            .record_failure(self.plugin_id.clone(), hook, None, error);
    }

    pub fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }

    pub fn workspace(&self) -> &crate::WorkspaceSnapshot {
        &self.workspace
    }

    pub fn cwd(&self) -> &std::path::Path {
        self.workspace.cwd()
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InputSource {
    Interactive,
    Rpc,
    Extension,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InputStreamingBehavior {
    Steer,
    FollowUp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputEvent {
    pub text: String,
    pub images: Option<Vec<crate::ImageContent>>,
    pub source: InputSource,
    pub streaming_behavior: Option<InputStreamingBehavior>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputPatch {
    Continue,
    Transform {
        text: String,
        images: Option<Vec<crate::ImageContent>>,
    },
    Handled,
}

pub struct RegisterContext<'a> {
    owner: PluginId,
    registries: &'a mut RegistriesBuilder,
}

impl<'a> RegisterContext<'a> {
    fn new(owner: PluginId, registries: &'a mut RegistriesBuilder) -> Self {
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
}

#[derive(Debug, Clone)]
pub struct BeforeAgentStartEvent {
    pub system_prompt: String,
    pub prompt_state: Option<crate::RunSystemPrompt>,
    pub input_messages: Vec<Message>,
    pub active_tools: Vec<String>,
    pub provider_id: ProviderId,
    pub model_id: ModelId,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BeforeAgentStartPatch {
    pub prompt_contributions: Vec<pi_core::PromptContribution>,
    pub system_prompt: Option<String>,
    pub prompt_state: Option<crate::RunSystemPrompt>,
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentStartEvent;

#[derive(Debug, Clone, PartialEq)]
pub struct AgentEndEvent {
    pub messages: Vec<Message>,
}

/// Fired by product/session orchestration after the low-level Agent is idle
/// and no automatic retry, compaction, or queued continuation remains.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentSettledEvent {
    pub aborted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnStartEvent {
    pub turn_index: u64,
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnEndEvent {
    pub boundary: Option<BoundaryState>,
    pub message_entry_id: Option<String>,
    pub tool_result_entry_ids: Vec<String>,
    pub turn_index: u64,
    pub message: Arc<AssistantMessage>,
    pub tool_results: Vec<ToolResultMessage>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MessageStartEvent {
    pub message: Message,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MessageUpdateEvent {
    /// O(1) handle to the live cumulative partial. Materialize only when a
    /// hook genuinely needs the complete message.
    pub stream: AssistantStream,
    /// Shared current delta. Cloning the hook event never clones delta bytes.
    pub update: Arc<StreamEvent>,
}

impl MessageUpdateEvent {
    pub fn update(&self) -> &StreamEvent {
        self.update.as_ref()
    }

    pub fn snapshot(&self) -> Option<AssistantMessage> {
        self.stream.snapshot()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MessageEndEvent {
    pub message: Message,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MessageEndPatch {
    pub message: Option<Message>,
}

#[derive(Debug, Clone)]
pub struct ToolExecutionStartEvent {
    pub tool_call_id: ToolCallId,
    pub tool_name: String,
    pub args: Arc<RawValue>,
}

#[derive(Debug, Clone)]
pub struct ToolExecutionUpdateEvent {
    pub tool_call_id: ToolCallId,
    pub tool_name: String,
    pub args: Arc<RawValue>,
    pub partial_result: ToolResult,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolExecutionEndEvent {
    pub duration_ms: Option<u64>,
    pub tool_call_id: ToolCallId,
    pub tool_name: String,
    pub result: ToolResult,
    pub is_error: bool,
}

#[derive(Debug, Clone)]
pub struct ContextEvent {
    /// Shared read view. Return an owned replacement to change the next hook's input.
    pub messages: Arc<Vec<Message>>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContextPatch {
    pub messages: Option<Vec<Message>>,
}

/// An adapter may execute adjacent context hooks in one transport operation.
/// Each context retains its plugin identity and registration order. Implementations
/// must validate replacements and isolate hook failures before continuing the chain.
#[async_trait]
pub trait ContextHookBatch: Send + Sync {
    async fn context(
        &self,
        contexts: Vec<AgentPluginContext>,
        event: ContextEvent,
    ) -> std::result::Result<ContextPatch, PluginError>;
}

#[derive(Debug, Clone)]
pub struct ToolCallEvent {
    pub assistant_message: AssistantMessage,
    pub tool_call: ToolCall,
    pub validated_args: Arc<RawValue>,
    pub context: Arc<crate::AgentContext>,
    /// The owning call for nested execution; absent for model-issued calls.
    pub parent_tool_call_id: Option<ToolCallId>,
}

#[derive(Debug, Clone, Default)]
pub struct ToolCallPatch {
    pub arguments: Option<Arc<RawValue>>,
    pub block: Option<ToolCallBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallBlock {
    pub reason: String,
    pub terminate: bool,
}

#[derive(Debug, Clone)]
pub struct ToolResultEvent {
    pub assistant_message: AssistantMessage,
    pub tool_call: ToolCall,
    pub validated_args: Arc<RawValue>,
    pub result: ToolResult,
    pub context: Arc<crate::AgentContext>,
    /// The run's abort signal settled this call before its tool returned, so
    /// `result` is the scheduler's placeholder rather than the tool's own.
    /// The tool may still have had effects; it is the only reliable way to
    /// tell an interruption from a tool that reported the same text.
    pub interrupted: bool,
    pub parent_tool_call_id: Option<ToolCallId>,
}

#[derive(Debug, Clone, Default)]
pub struct ToolResultPatch {
    pub content: Option<Vec<ContentBlock>>,
    /// Replacing content without this field drops potentially stale structured output.
    pub structured_content: Option<Arc<RawValue>>,
    pub details: Option<Arc<RawValue>>,
    pub usage: Option<Usage>,
    pub added_tool_names: Option<Vec<String>>,
    pub is_error: Option<bool>,
    pub terminate: Option<bool>,
}

impl ToolResultPatch {
    pub fn apply(self, result: &mut ToolResult) {
        if let Some(content) = self.content {
            result.content = content;
            result.structured_content = None;
        }
        if let Some(structured_content) = self.structured_content {
            result.structured_content = Some(structured_content);
        }
        if let Some(details) = self.details {
            result.details = Some(details);
        }
        if let Some(usage) = self.usage {
            result.usage = Some(usage);
        }
        if let Some(added_tool_names) = self.added_tool_names {
            result.added_tool_names = Some(added_tool_names);
        }
        if let Some(is_error) = self.is_error {
            result.is_error = is_error;
        }
        if let Some(terminate) = self.terminate {
            result.terminate = terminate;
        }
    }
}

define_hooks! {
    /// A `Plugin` callback that can be routed independently.
    AgentHook {
        Input => "input",
        BeforeAgentStart => "before_agent_start",
        AgentStart => "agent_start",
        AgentEnd => "agent_end",
        AgentSettled => "agent_settled",
        TurnStart => "turn_start",
        TurnEnd => "turn_end",
        MessageStart => "message_start",
        MessageUpdate => "message_update",
        MessageEnd => "message_end",
        ToolExecutionStart => "tool_execution_start",
        ToolExecutionUpdate => "tool_execution_update",
        ToolExecutionEnd => "tool_execution_end",
        Context => "context",
        ToolCall => "tool_call",
        ToolResult => "tool_result",
        AgentBeforeSettle => "agent_before_settle",
    }
}

const AGENT_HOOKS: [AgentHook; 17] = [
    AgentHook::Input,
    AgentHook::BeforeAgentStart,
    AgentHook::AgentStart,
    AgentHook::AgentEnd,
    AgentHook::AgentSettled,
    AgentHook::TurnStart,
    AgentHook::TurnEnd,
    AgentHook::MessageStart,
    AgentHook::MessageUpdate,
    AgentHook::MessageEnd,
    AgentHook::ToolExecutionStart,
    AgentHook::ToolExecutionUpdate,
    AgentHook::ToolExecutionEnd,
    AgentHook::Context,
    AgentHook::ToolCall,
    AgentHook::ToolResult,
    AgentHook::AgentBeforeSettle,
];

impl AgentHook {
    const COUNT: usize = AGENT_HOOKS.len();

    const fn index(self) -> usize {
        self as usize
    }
}

/// The exact runtime callbacks implemented by an `Plugin`.
///
/// Plugin authors normally do not construct this value themselves. The
/// `#[pi_plugin::plugin]` and `#[pi_plugin::native_plugin]` attributes derive
/// it from the callback methods present on the trait implementation and also
/// expand async callbacks without a companion `#[async_trait]` attribute.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgentHookInterests(u32);

impl AgentHookInterests {
    pub const fn from_hooks(hooks: &[AgentHook]) -> Self {
        let mut bits = 0_u32;
        let mut index = 0;
        while index < hooks.len() {
            bits |= 1_u32 << hooks[index].index();
            index += 1;
        }
        Self(bits)
    }

    pub const fn contains(self, hook: AgentHook) -> bool {
        self.0 & (1_u32 << hook.index()) != 0
    }
}

/// Implement with `#[pi_plugin::plugin]`; the attribute derives hook
/// interests and supplies the async-trait expansion.
#[async_trait]
pub trait Plugin: Send + Sync {
    /// Typed construction inputs, excluded from the runtime trait object.
    /// `#[pi_plugin::plugin]` supplies `()` when this type is omitted.
    type Options: serde::de::DeserializeOwned + Send + Sync + 'static
    where
        Self: Sized;

    /// Reads configuration, validates options and constructs an unpublished instance.
    /// Return `None` to disable this plugin for the candidate generation. Start
    /// background work in `session_start`, after generation validation.
    /// Plugins requiring host-injected resources may use a closure factory instead;
    /// the default rejects typed preparation for those plugins.
    fn prepare(
        _context: &crate::PrepareContext,
        _options: Self::Options,
    ) -> crate::PrepareResult<Option<Self>>
    where
        Self: Sized,
    {
        Err(crate::PrepareError::initialization(format!(
            "{} requires a host-provided factory or an implementation of Plugin::prepare",
            std::any::type_name::<Self>()
        )))
    }

    fn id(&self) -> PluginId;

    /// Declares the Agent callbacks this plugin implements. Use `#[pi_plugin::plugin]`
    /// so this stays synchronized with the implementation.
    fn hook_interests(&self) -> AgentHookInterests;

    fn session_hook_interests(&self) -> SessionHookInterests;

    fn register(&self, _context: &mut RegisterContext<'_>) -> Result<()> {
        Ok(())
    }

    async fn input(
        &self,
        _context: InputContext,
        _event: InputEvent,
    ) -> std::result::Result<InputPatch, PluginError> {
        Ok(InputPatch::Continue)
    }

    async fn before_agent_start(
        &self,
        _context: AgentPluginContext,
        _event: BeforeAgentStartEvent,
    ) -> std::result::Result<BeforeAgentStartPatch, PluginError> {
        Ok(BeforeAgentStartPatch::default())
    }

    async fn agent_start(
        &self,
        _context: AgentPluginContext,
        _event: AgentStartEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }
    async fn agent_end(
        &self,
        _context: AgentPluginContext,
        _event: AgentEndEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }
    async fn agent_settled(
        &self,
        _context: AgentPluginContext,
        _event: AgentSettledEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }
    async fn turn_start(
        &self,
        _context: AgentPluginContext,
        _event: TurnStartEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }
    async fn turn_end(
        &self,
        _context: AgentPluginContext,
        _event: TurnEndEvent,
    ) -> std::result::Result<BoundaryResult, PluginError> {
        Ok(BoundaryResult::default())
    }
    async fn agent_before_settle(
        &self,
        _context: AgentPluginContext,
        _event: AgentBeforeSettleEvent,
    ) -> std::result::Result<BoundaryResult, PluginError> {
        Ok(BoundaryResult::default())
    }
    /// Adapters may expose multiple handlers while retaining their single plugin identity.
    #[doc(hidden)]
    async fn boundary_hook_count(
        &self,
        _context: AgentPluginContext,
        _hook: AgentHook,
        _dispatch_id: u64,
    ) -> std::result::Result<usize, PluginError> {
        Ok(1)
    }
    #[doc(hidden)]
    async fn boundary_hook(
        &self,
        context: AgentPluginContext,
        event: SessionBoundaryEvent,
        _dispatch_id: u64,
        _index: usize,
    ) -> std::result::Result<BoundaryResult, PluginError> {
        match event {
            SessionBoundaryEvent::TurnEnd(event) => self.turn_end(context, event).await,
            SessionBoundaryEvent::BeforeSettle(event) => {
                self.agent_before_settle(context, event).await
            }
        }
    }
    #[doc(hidden)]
    fn boundary_hook_finished(&self, _dispatch_id: u64) {}
    async fn message_start(
        &self,
        _context: AgentPluginContext,
        _event: MessageStartEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }
    async fn message_update(
        &self,
        _context: AgentPluginContext,
        _event: MessageUpdateEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }
    async fn message_end(
        &self,
        _context: AgentPluginContext,
        _event: MessageEndEvent,
    ) -> std::result::Result<MessageEndPatch, PluginError> {
        Ok(MessageEndPatch::default())
    }
    async fn tool_execution_start(
        &self,
        _context: AgentPluginContext,
        _event: ToolExecutionStartEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }
    async fn tool_execution_update(
        &self,
        _context: AgentPluginContext,
        _event: ToolExecutionUpdateEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }
    async fn tool_execution_end(
        &self,
        _context: AgentPluginContext,
        _event: ToolExecutionEndEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }

    /// Return the same batch object for hooks sharing a transport. Its identity
    /// must remain stable for this plugin generation. Unrelated hooks split a batch.
    fn context_hook_batch(&self) -> Option<&dyn ContextHookBatch> {
        None
    }

    async fn context(
        &self,
        _context: AgentPluginContext,
        _event: ContextEvent,
    ) -> std::result::Result<ContextPatch, PluginError> {
        Ok(ContextPatch::default())
    }

    async fn tool_call(
        &self,
        _context: AgentPluginContext,
        _event: ToolCallEvent,
    ) -> std::result::Result<ToolCallPatch, PluginError> {
        Ok(ToolCallPatch::default())
    }

    async fn tool_result(
        &self,
        _context: AgentPluginContext,
        _event: ToolResultEvent,
    ) -> std::result::Result<ToolResultPatch, PluginError> {
        Ok(ToolResultPatch::default())
    }
    async fn session_start(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionStartEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }

    async fn session_info_changed(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionInfoChangedEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }

    async fn model_select(
        &self,
        _context: &SessionPluginContext,
        _event: &ModelSelectEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }

    async fn thinking_level_select(
        &self,
        _context: &SessionPluginContext,
        _event: &ThinkingLevelSelectEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }

    async fn user_bash(
        &self,
        _context: &SessionPluginContext,
        _event: &UserBashEvent,
    ) -> std::result::Result<Option<UserBashOverride>, PluginError> {
        Ok(None)
    }

    async fn session_before_switch(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionBeforeSwitchEvent,
    ) -> std::result::Result<Option<SessionBeforeSwitchResult>, PluginError> {
        Ok(None)
    }

    async fn session_before_fork(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionBeforeForkEvent,
    ) -> std::result::Result<Option<SessionBeforeForkResult>, PluginError> {
        Ok(None)
    }

    async fn session_before_compact(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionBeforeCompactEvent,
    ) -> std::result::Result<Option<SessionBeforeCompactResult>, PluginError> {
        Ok(None)
    }

    async fn session_compact(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionCompactEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }

    async fn session_compact_failed(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionCompactFailedEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }

    async fn session_shutdown(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionShutdownEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }

    async fn session_before_tree(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionBeforeTreeEvent,
    ) -> std::result::Result<Option<SessionBeforeTreeResult>, PluginError> {
        Ok(None)
    }

    async fn session_tree(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionTreeEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }
}

pub(super) struct RegisteredPlugin {
    pub(super) id: PluginId,
    pub(super) plugin: Arc<dyn Plugin>,
}

struct AgentHookRoutes {
    plugin_indices: [Vec<usize>; AgentHook::COUNT],
}

impl Default for AgentHookRoutes {
    fn default() -> Self {
        Self {
            plugin_indices: std::array::from_fn(|_| Vec::new()),
        }
    }
}

impl AgentHookRoutes {
    fn add(&mut self, hook: AgentHook, plugin_index: usize) {
        self.plugin_indices[hook.index()].push(plugin_index);
    }

    fn get(&self, hook: AgentHook) -> &[usize] {
        &self.plugin_indices[hook.index()]
    }
}

fn same_message_role(left: &Message, right: &Message) -> bool {
    matches!(
        (left, right),
        (Message::System(_), Message::System(_))
            | (Message::User(_), Message::User(_))
            | (Message::Assistant(_), Message::Assistant(_))
            | (Message::ToolResult(_), Message::ToolResult(_))
            | (Message::Custom(_), Message::Custom(_))
    )
}

pub struct PluginDriver {
    pub(super) plugins: Vec<RegisteredPlugin>,
    routes: AgentHookRoutes,
    context_batches: Vec<Vec<usize>>,
    session_routes: [Vec<usize>; SESSION_HOOKS.len()],
    pub(super) diagnostics: PluginDiagnosticSink,
    context_epoch: PluginContextEpoch,
}

macro_rules! agent_observers {
    ($($method:ident: $hook:ident => $event:ty),* $(,)?) => {
        $(pub async fn $method(
            &self,
            run_id: &RunId,
            cwd: &std::path::Path,
            signal: &AbortSignal,
            event: $event,
        ) {
            for registered in self.interested_plugins(AgentHook::$hook) {
                let context = self.agent_plugin_context(registered, run_id, cwd, signal);
                let event = event.clone();
                let outcome = crate::unwind::catch_async_unwind(|| {
                    registered.plugin.$method(context, event)
                })
                .await
                .unwrap_or_else(|panic_msg| {
                    Err(crate::unwind::hook_panic_error(
                        registered.id.clone(),
                        AgentHook::$hook.as_str(),
                        panic_msg,
                    ))
                });
                if let Err(error) = outcome {
                    self.record_error(registered, AgentHook::$hook, error);
                }
            }
        })*
    };
}

impl PluginDriver {
    agent_observers! {
        agent_start: AgentStart => AgentStartEvent,
        agent_end: AgentEnd => AgentEndEvent,
        agent_settled: AgentSettled => AgentSettledEvent,
        turn_start: TurnStart => TurnStartEvent,
        turn_end: TurnEnd => TurnEndEvent,
        message_start: MessageStart => MessageStartEvent,
        message_update: MessageUpdate => MessageUpdateEvent,
        tool_execution_start: ToolExecutionStart => ToolExecutionStartEvent,
        tool_execution_update: ToolExecutionUpdate => ToolExecutionUpdateEvent,
        tool_execution_end: ToolExecutionEnd => ToolExecutionEndEvent,
    }

    pub fn new(plugins: Vec<Arc<dyn Plugin>>) -> Result<Self> {
        Self::new_with_context(plugins, PluginContextEpoch::unavailable())
    }

    pub fn new_with_context(
        plugins: Vec<Arc<dyn Plugin>>,
        context_epoch: PluginContextEpoch,
    ) -> Result<Self> {
        let mut seen = std::collections::HashSet::new();
        let mut registered = Vec::with_capacity(plugins.len());
        let mut routes = AgentHookRoutes::default();
        let mut session_routes: [Vec<usize>; SESSION_HOOKS.len()] =
            std::array::from_fn(|_| Vec::new());
        for plugin in plugins {
            let id = plugin.id();
            if !seen.insert(id.clone()) {
                return Err(CoreError::DuplicatePlugin(id.to_string()));
            }
            let interests = plugin.hook_interests();
            let plugin_index = registered.len();
            for hook in AGENT_HOOKS {
                if interests.contains(hook) {
                    routes.add(hook, plugin_index);
                }
            }
            for hook in SESSION_HOOKS {
                if plugin.session_hook_interests().contains(hook) {
                    session_routes[hook as usize].push(plugin_index);
                }
            }
            registered.push(RegisteredPlugin { id, plugin });
        }
        let mut context_batches: Vec<Vec<usize>> = Vec::new();
        for &index in routes.get(AgentHook::Context) {
            let previous = context_batches
                .last()
                .and_then(|batch| batch.last())
                .copied();
            let same_batch = previous.is_some_and(|previous| {
                match (
                    registered[previous].plugin.context_hook_batch(),
                    registered[index].plugin.context_hook_batch(),
                ) {
                    (Some(left), Some(right)) => std::ptr::eq(left, right),
                    _ => false,
                }
            });
            if same_batch {
                context_batches
                    .last_mut()
                    .expect("previous batch")
                    .push(index);
            } else {
                context_batches.push(vec![index]);
            }
        }
        let diagnostics = PluginDiagnosticSink::default();
        Ok(Self {
            plugins: registered,
            routes,
            context_batches,
            session_routes,
            diagnostics,
            context_epoch,
        })
    }

    pub fn context_parts(&self) -> ContextParts {
        self.context_epoch.context()
    }

    pub fn command_context_parts(&self) -> CommandContextParts {
        self.context_epoch.command_context()
    }

    pub fn plugin_order(&self) -> Vec<PluginId> {
        self.plugins
            .iter()
            .map(|plugin| plugin.id.clone())
            .collect()
    }

    pub fn observe_diagnostics(
        &self,
        observer: super::diagnostics::PluginDiagnosticObserver,
    ) -> super::diagnostics::PluginDiagnosticSubscription {
        self.diagnostics.observe(observer)
    }

    pub fn diagnostics(&self) -> Vec<PluginDiagnostic> {
        self.diagnostics.snapshot()
    }

    pub fn take_diagnostics(&self) -> Vec<PluginDiagnostic> {
        self.diagnostics.take()
    }

    pub(super) fn session_plugins(
        &self,
        hook: SessionHook,
    ) -> impl Iterator<Item = &RegisteredPlugin> {
        self.session_routes[hook as usize]
            .iter()
            .map(|&index| &self.plugins[index])
    }

    pub(super) fn interested_plugins(
        &self,
        hook: AgentHook,
    ) -> impl Iterator<Item = &RegisteredPlugin> {
        self.routes
            .get(hook)
            .iter()
            .map(|&index| &self.plugins[index])
    }

    pub(super) fn agent_plugin_context(
        &self,
        registered: &RegisteredPlugin,
        run_id: &RunId,
        cwd: &std::path::Path,
        signal: &AbortSignal,
    ) -> AgentPluginContext {
        let context = self.context_parts();
        AgentPluginContext {
            plugin_id: registered.id.clone(),
            run_id: run_id.clone(),
            workspace: context.workspace_or_cwd(cwd),
            abort_signal: signal.clone(),
            session: context.session,
            models: context.models,
            ui: context.ui,
            diagnostics: self.diagnostics.clone(),
        }
    }

    fn record_error(&self, registered: &RegisteredPlugin, hook: AgentHook, error: PluginError) {
        self.diagnostics
            .record_failure(registered.id.clone(), hook, None, &error);
    }

    /// Chains input transformations in plugin registration order. A handled
    /// result short-circuits the remaining plugins.
    pub async fn input(
        &self,
        cwd: &std::path::Path,
        signal: &AbortSignal,
        mut event: InputEvent,
    ) -> std::result::Result<InputPatch, PluginError> {
        let original = event.clone();
        for registered in self.interested_plugins(AgentHook::Input) {
            let context = self.context_parts();
            let context = InputContext {
                plugin_id: registered.id.clone(),
                workspace: context.workspace_or_cwd(cwd),
                abort_signal: signal.clone(),
                session: context.session,
                models: context.models,
                ui: context.ui,
                diagnostics: self.diagnostics.clone(),
            };
            let event_clone = event.clone();
            let outcome =
                crate::unwind::catch_async_unwind(|| registered.plugin.input(context, event_clone))
                    .await
                    .unwrap_or_else(|panic_msg| {
                        Err(crate::unwind::hook_panic_error(
                            registered.id.clone(),
                            AgentHook::Input.as_str(),
                            panic_msg,
                        ))
                    });
            let patch = match outcome {
                Ok(patch) => patch,
                Err(error) => {
                    self.record_error(registered, AgentHook::Input, error);
                    continue;
                }
            };
            match patch {
                InputPatch::Continue => {}
                InputPatch::Transform { text, images } => {
                    event.text = text;
                    if images.is_some() {
                        event.images = images;
                    }
                }
                InputPatch::Handled => return Ok(InputPatch::Handled),
            }
        }
        if event == original {
            Ok(InputPatch::Continue)
        } else {
            Ok(InputPatch::Transform {
                text: event.text,
                images: event.images,
            })
        }
    }

    pub fn register_all(&self, registries: &mut RegistriesBuilder) -> Result<()> {
        for registered in &self.plugins {
            let mut context = RegisterContext::new(registered.id.clone(), registries);
            crate::unwind::catch_sync_unwind(|| registered.plugin.register(&mut context))
                .map_err(|panic_msg| {
                    CoreError::Plugin(PluginError::Registration(format!(
                        "plugin {} panicked during register: {panic_msg}",
                        registered.id
                    )))
                })??;
        }
        Ok(())
    }

    pub async fn before_agent_start(
        &self,
        run_id: &RunId,
        cwd: &std::path::Path,
        signal: &AbortSignal,
        mut event: BeforeAgentStartEvent,
    ) -> std::result::Result<BeforeAgentStartPatch, PluginError> {
        let mut messages = Vec::new();
        let mut prompt_contributions = Vec::new();
        for registered in self.interested_plugins(AgentHook::BeforeAgentStart) {
            let context = self.agent_plugin_context(registered, run_id, cwd, signal);
            let event_clone = event.clone();
            let outcome = crate::unwind::catch_async_unwind(|| {
                registered.plugin.before_agent_start(context, event_clone)
            })
            .await
            .unwrap_or_else(|panic_msg| {
                Err(crate::unwind::hook_panic_error(
                    registered.id.clone(),
                    AgentHook::BeforeAgentStart.as_str(),
                    panic_msg,
                ))
            });
            let patch = match outcome {
                Ok(patch) => patch,
                Err(error) => {
                    self.record_error(registered, AgentHook::BeforeAgentStart, error);
                    continue;
                }
            };
            if let Some(prompt_state) = patch.prompt_state {
                event.system_prompt = prompt_state.text().to_string();
                event.active_tools = prompt_state.active_tools().to_vec();
                event.prompt_state = Some(prompt_state);
            }
            if let Some(system_prompt) = patch.system_prompt {
                if let Some(state) = event.prompt_state.take() {
                    event.prompt_state = Some(state.with_text(system_prompt.clone()));
                }
                event.system_prompt = system_prompt;
            }
            prompt_contributions.extend(patch.prompt_contributions);
            messages.extend(patch.messages);
        }
        Ok(BeforeAgentStartPatch {
            prompt_contributions,
            system_prompt: Some(event.system_prompt),
            prompt_state: event.prompt_state,
            messages,
        })
    }

    pub async fn message_end(
        &self,
        run_id: &RunId,
        cwd: &std::path::Path,
        signal: &AbortSignal,
        mut event: MessageEndEvent,
    ) -> Message {
        for registered in self.interested_plugins(AgentHook::MessageEnd) {
            let context = self.agent_plugin_context(registered, run_id, cwd, signal);
            let event_clone = event.clone();
            let outcome = crate::unwind::catch_async_unwind(|| {
                registered.plugin.message_end(context, event_clone)
            })
            .await
            .unwrap_or_else(|panic_msg| {
                Err(crate::unwind::hook_panic_error(
                    registered.id.clone(),
                    AgentHook::MessageEnd.as_str(),
                    panic_msg,
                ))
            });
            let patch = match outcome {
                Ok(patch) => patch,
                Err(error) => {
                    self.record_error(registered, AgentHook::MessageEnd, error);
                    continue;
                }
            };
            if let Some(replacement) = patch.message {
                if same_message_role(&event.message, &replacement) {
                    event.message = replacement;
                } else {
                    self.diagnostics.record(
                        registered.id.clone(),
                        AgentHook::MessageEnd,
                        None,
                        "message_end handlers must return a message with the same role",
                    );
                }
            }
        }
        event.message
    }

    pub async fn context(
        &self,
        run_id: &RunId,
        cwd: &std::path::Path,
        signal: &AbortSignal,
        messages: Vec<Message>,
    ) -> std::result::Result<Vec<Message>, PluginError> {
        if self.context_batches.is_empty() {
            return Ok(messages);
        }
        let mut messages = Arc::new(messages);
        for batch in &self.context_batches {
            let registered = &self.plugins[batch[0]];
            let event = ContextEvent {
                messages: Arc::clone(&messages),
            };
            let result = match registered.plugin.context_hook_batch() {
                Some(handler) => {
                    let contexts = batch
                        .iter()
                        .map(|&index| {
                            self.agent_plugin_context(&self.plugins[index], run_id, cwd, signal)
                        })
                        .collect();
                    crate::unwind::catch_async_unwind(|| handler.context(contexts, event))
                        .await
                        .unwrap_or_else(|panic_msg| {
                            Err(crate::unwind::hook_panic_error(
                                registered.id.clone(),
                                AgentHook::Context.as_str(),
                                panic_msg,
                            ))
                        })
                }
                None => {
                    let context = self.agent_plugin_context(registered, run_id, cwd, signal);
                    crate::unwind::catch_async_unwind(|| registered.plugin.context(context, event))
                        .await
                        .unwrap_or_else(|panic_msg| {
                            Err(crate::unwind::hook_panic_error(
                                registered.id.clone(),
                                AgentHook::Context.as_str(),
                                panic_msg,
                            ))
                        })
                }
            };
            let patch = match result {
                Ok(patch) => patch,
                Err(error) => {
                    for &index in batch {
                        self.diagnostics.record_failure(
                            self.plugins[index].id.clone(),
                            AgentHook::Context,
                            None,
                            &error,
                        );
                    }
                    continue;
                }
            };
            if let Some(replacement) = patch.messages {
                messages = Arc::new(replacement);
            }
        }
        Ok(Arc::unwrap_or_clone(messages))
    }

    pub async fn tool_call(
        &self,
        run_id: &RunId,
        cwd: &std::path::Path,
        signal: &AbortSignal,
        event: ToolCallEvent,
    ) -> std::result::Result<ToolCallPatch, PluginError> {
        let mut arguments = event.validated_args;
        for registered in self.interested_plugins(AgentHook::ToolCall) {
            let context = self.agent_plugin_context(registered, run_id, cwd, signal);
            let call_event = ToolCallEvent {
                assistant_message: event.assistant_message.clone(),
                tool_call: event.tool_call.clone(),
                validated_args: arguments.clone(),
                context: Arc::clone(&event.context),
                parent_tool_call_id: event.parent_tool_call_id.clone(),
            };
            let patch = crate::unwind::catch_async_unwind(|| {
                registered.plugin.tool_call(context, call_event)
            })
            .await
            .unwrap_or_else(|panic_msg| {
                Err(crate::unwind::hook_panic_error(
                    registered.id.clone(),
                    "tool_call",
                    panic_msg,
                ))
            })
            // Pi propagates tool_call failures to the fail-closed tool result;
            // unlike observer failures they do not also emit extension_error.
            .map_err(|error| error.with_hook(registered.id.clone(), "tool_call"))?;
            if let Some(replacement) = patch.arguments {
                arguments = replacement;
            }
            if let Some(block) = patch.block {
                return Ok(ToolCallPatch {
                    arguments: Some(arguments),
                    block: Some(block),
                });
            }
        }
        Ok(ToolCallPatch {
            arguments: Some(arguments),
            block: None,
        })
    }

    pub async fn tool_result(
        &self,
        run_id: &RunId,
        cwd: &std::path::Path,
        signal: &AbortSignal,
        event: ToolResultEvent,
    ) -> std::result::Result<ToolResult, PluginError> {
        let mut result = event.result;
        for registered in self.interested_plugins(AgentHook::ToolResult) {
            let current_event = ToolResultEvent {
                assistant_message: event.assistant_message.clone(),
                tool_call: event.tool_call.clone(),
                validated_args: event.validated_args.clone(),
                result: result.clone(),
                context: Arc::clone(&event.context),
                interrupted: event.interrupted,
                parent_tool_call_id: event.parent_tool_call_id.clone(),
            };
            let context = self.agent_plugin_context(registered, run_id, cwd, signal);
            let outcome = crate::unwind::catch_async_unwind(|| {
                registered.plugin.tool_result(context, current_event)
            })
            .await
            .unwrap_or_else(|panic_msg| {
                Err(crate::unwind::hook_panic_error(
                    registered.id.clone(),
                    AgentHook::ToolResult.as_str(),
                    panic_msg,
                ))
            });
            match outcome {
                Ok(patch) => patch.apply(&mut result),
                Err(error) => self.record_error(registered, AgentHook::ToolResult, error),
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::{AbortHandle, AssistantStreamId, AssistantStreamView};

    struct RegistrationOnlyPlugin {
        registrations: Arc<AtomicUsize>,
    }

    #[pi_plugin::plugin]
    impl Plugin for RegistrationOnlyPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("registration-only")
        }

        fn register(&self, _context: &mut RegisterContext<'_>) -> Result<()> {
            self.registrations.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    struct InputPlugin {
        id: &'static str,
        suffix: &'static str,
        calls: Arc<Mutex<Vec<&'static str>>>,
    }

    struct MessageUpdateProbe {
        id: &'static str,
        stream_ids: Arc<Mutex<Vec<String>>>,
    }

    struct StaticAssistantStream(AssistantMessage);

    impl AssistantStreamView for StaticAssistantStream {
        fn snapshot(&self) -> Option<AssistantMessage> {
            Some(self.0.clone())
        }
    }

    #[pi_plugin::plugin]
    impl Plugin for MessageUpdateProbe {
        fn id(&self) -> PluginId {
            PluginId::new(self.id)
        }

        async fn message_update(
            &self,
            _context: AgentPluginContext,
            event: MessageUpdateEvent,
        ) -> std::result::Result<(), PluginError> {
            self.stream_ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event.stream.id().to_string());
            Ok(())
        }
    }

    #[pi_plugin::plugin]
    impl Plugin for InputPlugin {
        fn id(&self) -> PluginId {
            PluginId::new(self.id)
        }

        async fn input(
            &self,
            _context: InputContext,
            event: InputEvent,
        ) -> std::result::Result<InputPatch, PluginError> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(self.id);
            Ok(InputPatch::Transform {
                text: format!("{}{}", event.text, self.suffix),
                images: event.images,
            })
        }
    }

    #[tokio::test]
    async fn derives_hook_routes_without_skipping_registration_or_ordered_chaining() {
        let registrations = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let plugins: Vec<Arc<dyn Plugin>> = vec![
            Arc::new(RegistrationOnlyPlugin {
                registrations: Arc::clone(&registrations),
            }),
            Arc::new(InputPlugin {
                id: "first-input",
                suffix: "-first",
                calls: Arc::clone(&calls),
            }),
            Arc::new(InputPlugin {
                id: "second-input",
                suffix: "-second",
                calls: Arc::clone(&calls),
            }),
        ];
        let driver = PluginDriver::new(plugins).unwrap();

        assert_eq!(driver.routes.get(AgentHook::Input), &[1, 2]);
        assert!(driver.routes.get(AgentHook::Context).is_empty());

        driver.register_all(&mut RegistriesBuilder::new()).unwrap();
        assert_eq!(registrations.load(Ordering::Relaxed), 1);

        let (_abort, signal) = AbortHandle::new();
        let patch = driver
            .input(
                std::path::Path::new("."),
                &signal,
                InputEvent {
                    text: "seed".to_string(),
                    images: None,
                    source: InputSource::Interactive,
                    streaming_behavior: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            patch,
            InputPatch::Transform {
                text: "seed-first-second".to_string(),
                images: None,
            }
        );
        assert_eq!(
            *calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec!["first-input", "second-input"]
        );
    }

    #[tokio::test]
    async fn message_update_hooks_share_one_live_stream_handle() {
        let stream_ids = Arc::new(Mutex::new(Vec::new()));
        let driver = PluginDriver::new(vec![
            Arc::new(MessageUpdateProbe {
                id: "first-update-probe",
                stream_ids: Arc::clone(&stream_ids),
            }),
            Arc::new(MessageUpdateProbe {
                id: "second-update-probe",
                stream_ids: Arc::clone(&stream_ids),
            }),
        ])
        .unwrap();
        let message = Arc::new(AssistantMessage {
            duration_ms: None,
            thinking_level: None,
            content: Vec::new(),
            api: "test".to_string(),
            provider: ProviderId::new("scripted"),
            model: ModelId::new("test"),
            provider_thinking_level: None,
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: crate::StopReason::Pending,
            error_message: None,
            deferred: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp_ms: 0,
        });
        let stream = AssistantStream::new(
            AssistantStreamId::new("stream-1"),
            Arc::new(StaticAssistantStream((*message).clone())),
        );
        let (_abort, signal) = AbortHandle::new();

        driver
            .message_update(
                &RunId::next(),
                std::path::Path::new("."),
                &signal,
                MessageUpdateEvent {
                    stream,
                    update: Arc::new(StreamEvent::TextDelta {
                        content_index: 0,
                        delta: "x".to_string(),
                    }),
                },
            )
            .await;

        assert_eq!(
            *stream_ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec!["stream-1", "stream-1"]
        );
    }

    #[test]
    fn hook_names_do_not_have_a_wildcard_fallback() {
        for hook in AGENT_HOOKS {
            let name = match hook {
                AgentHook::Input => "input",
                AgentHook::BeforeAgentStart => "before_agent_start",
                AgentHook::AgentStart => "agent_start",
                AgentHook::AgentEnd => "agent_end",
                AgentHook::AgentSettled => "agent_settled",
                AgentHook::AgentBeforeSettle => "agent_before_settle",
                AgentHook::TurnStart => "turn_start",
                AgentHook::TurnEnd => "turn_end",
                AgentHook::MessageStart => "message_start",
                AgentHook::MessageUpdate => "message_update",
                AgentHook::MessageEnd => "message_end",
                AgentHook::ToolExecutionStart => "tool_execution_start",
                AgentHook::ToolExecutionUpdate => "tool_execution_update",
                AgentHook::ToolExecutionEnd => "tool_execution_end",
                AgentHook::Context => "context",
                AgentHook::ToolCall => "tool_call",
                AgentHook::ToolResult => "tool_result",
            };
            assert_eq!(AgentHook::from_name(name), Some(hook));
        }
        assert_eq!(AgentHook::from_name("all"), None);
        assert_eq!(AgentHook::from_name("unknown"), None);
    }

    struct PanickingAgentPlugin;

    #[pi_plugin::plugin]
    impl Plugin for PanickingAgentPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("panicking-agent")
        }

        async fn input(
            &self,
            _context: InputContext,
            _event: InputEvent,
        ) -> std::result::Result<InputPatch, PluginError> {
            tokio::task::yield_now().await;
            panic!("async input hook exploded");
        }

        async fn agent_start(
            &self,
            _context: AgentPluginContext,
            _event: AgentStartEvent,
        ) -> std::result::Result<(), PluginError> {
            panic!("observer exploded");
        }
    }

    #[tokio::test]
    async fn panicking_agent_hooks_are_isolated_and_recorded_as_diagnostics() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let driver = PluginDriver::new(vec![
            Arc::new(PanickingAgentPlugin),
            Arc::new(InputPlugin {
                id: "survivor",
                suffix: "-ok",
                calls: Arc::clone(&calls),
            }),
        ])
        .unwrap();

        let (_, signal) = AbortHandle::new();
        let cwd = std::path::Path::new("/tmp");
        driver
            .agent_start(&RunId::next(), cwd, &signal, AgentStartEvent)
            .await;
        let patch = driver
            .input(
                cwd,
                &signal,
                InputEvent {
                    text: "hello".to_string(),
                    images: None,
                    source: InputSource::Interactive,
                    streaming_behavior: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            patch,
            InputPatch::Transform {
                text: "hello-ok".to_string(),
                images: None,
            }
        );
        let diagnostics = driver.take_diagnostics();
        assert_eq!(diagnostics.len(), 2);
        assert!(diagnostics[0].message.contains("observer exploded"));
        assert!(diagnostics[1].message.contains("async input hook exploded"));
    }
}
