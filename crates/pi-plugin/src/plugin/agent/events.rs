use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::super::boundary::*;
use super::super::diagnostics::PluginError;
use super::super::session::*;
use super::{AgentPluginContext, InputContext, RegisterContext};
use crate::{
    AssistantMessage, AssistantStream, ContentBlock, Message, ModelId, PluginId, ProviderId,
    Result, StreamEvent, ToolCall, ToolCallId, ToolResult, ToolResultMessage, Usage,
};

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

pub(super) const AGENT_HOOKS: [AgentHook; 17] = [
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
    pub(super) const COUNT: usize = AGENT_HOOKS.len();

    pub(super) const fn index(self) -> usize {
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
