mod context;
mod driver;
mod events;

pub use context::{AgentPluginContext, InputContext, RegisterContext};
pub use driver::PluginDriver;
pub(super) use driver::RegisteredPlugin;
pub use events::{
    AgentEndEvent, AgentHook, AgentHookInterests, AgentSettledEvent, AgentStartEvent,
    BeforeAgentStartEvent, BeforeAgentStartPatch, ContextEvent, ContextHookBatch, ContextPatch,
    InputEvent, InputPatch, InputSource, InputStreamingBehavior, MessageEndEvent, MessageEndPatch,
    MessageStartEvent, MessageUpdateEvent, Plugin, ToolCallBlock, ToolCallEvent, ToolCallPatch,
    ToolExecutionEndEvent, ToolExecutionStartEvent, ToolExecutionUpdateEvent, ToolResultEvent,
    ToolResultPatch, TurnEndEvent, TurnStartEvent,
};
