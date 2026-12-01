use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use pi_core::{
    AbortHandle, AbortSignal, AgentContext, AgentEvent, ContentBlock, CustomMessage,
    CustomMessageContent, Message, ModelId, PluginId, ProviderId, StopReason, TextContent,
    ThinkingLevel, ToolCall, ToolCallId, ToolExecutionMode, ToolResult, ToolSpec, Usage,
    UserMessage,
};
use pi_plugin::{
    AgentPluginContext, ContextEvent, ContextPatch, Plugin, PluginError, RegisterContext,
    RegistriesBuilder, Tool, ToolCallEvent, ToolCallPatch, ToolContext, ToolError, ToolResultEvent,
    ToolResultPatch, ToolUpdateSink,
};
use pi_telemetry::TelemetryContext;
pub use pi_test_support::{RawValueExt, raw_json};
use pi_test_support::{raw_json_member, raw_json_value};
pub use serde_json::value::RawValue;
use tokio::sync::Notify;

use super::super::*;
use crate::EventError;

pub fn value_arguments(value: &str) -> Arc<RawValue> {
    raw_json_value(&serde_json::json!({ "value": value }))
}

pub fn object_member(input: &Arc<RawValue>, expected: &str) -> Result<Arc<RawValue>, ToolError> {
    raw_json_member(input, expected)
        .map_err(|error| ToolError::InvalidArguments(error.to_string()))?
        .ok_or_else(|| ToolError::InvalidArguments(format!("{expected} is required")))
}

pub fn value_member(input: &Arc<RawValue>) -> Result<Arc<RawValue>, ToolError> {
    object_member(input, "value")
}

pub fn string_member(input: &Arc<RawValue>, name: &str) -> Result<String, ToolError> {
    let value = object_member(input, name)?;
    serde_json::from_str(value.get())
        .map_err(|error| ToolError::InvalidArguments(error.to_string()))
}

pub fn string_value(input: &Arc<RawValue>) -> Result<String, ToolError> {
    let value = value_member(input)?;
    serde_json::from_str(value.get())
        .map_err(|error| ToolError::InvalidArguments(error.to_string()))
}

pub fn scalar_value_text(input: &Arc<RawValue>) -> Result<String, ToolError> {
    let value = value_member(input)?;
    Ok(serde_json::from_str::<String>(value.get()).unwrap_or_else(|_| value.get().to_owned()))
}

pub fn documents_wire_eq(left: &[Arc<RawValue>], right: &[Arc<RawValue>]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| left.wire_eq(right))
}

pub fn edit_arguments(old_text: &str, new_text: &str) -> Arc<RawValue> {
    raw_json_value(&serde_json::json!({
        "edits": [{ "oldText": old_text, "newText": new_text }]
    }))
}

pub fn decoded_edits(input: &Arc<RawValue>) -> Result<Vec<(String, String)>, ToolError> {
    let input: serde_json::Value = serde_json::from_str(input.get())
        .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
    input["edits"]
        .as_array()
        .ok_or_else(|| ToolError::InvalidArguments("edits must be an array".into()))?
        .iter()
        .map(|edit| {
            let old_text = edit["oldText"]
                .as_str()
                .ok_or_else(|| ToolError::InvalidArguments("oldText must be a string".into()))?;
            let new_text = edit["newText"]
                .as_str()
                .ok_or_else(|| ToolError::InvalidArguments("newText must be a string".into()))?;
            Ok((old_text.to_owned(), new_text.to_owned()))
        })
        .collect()
}

pub fn user(text: &str) -> Message {
    Message::User(UserMessage::text(text, 1))
}

pub fn custom(kind: &str, text: &str) -> Message {
    Message::custom(CustomMessage {
        custom_type: kind.to_string(),
        content: CustomMessageContent::Text(text.to_string()),
        display: false,
        details: None,
        timestamp_ms: 1,
    })
}

pub fn assistant(text: &str) -> Message {
    Message::assistant(text_response(text))
}

pub fn text_response(text: &str) -> AssistantMessage {
    AssistantMessage {
        duration_ms: None,
        thinking_level: None,
        content: vec![ContentBlock::Text(TextContent::new(text))],
        api: "scripted".to_string(),
        provider: ProviderId::new("scripted"),
        model: ModelId::new("test"),
        provider_thinking_level: None,
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        error_message: None,
        deferred: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp_ms: 1,
    }
}

pub fn roles(messages: &[Message]) -> Vec<&'static str> {
    messages
        .iter()
        .map(|message| match message {
            Message::User(_) => "user",
            Message::Assistant(_) => "assistant",
            Message::ToolResult(_) => "toolResult",
            Message::Custom(_) => "custom",
            Message::System(_) => "system",
        })
        .collect()
}

pub fn event_types(events: &[AgentEvent]) -> Vec<&'static str> {
    events
        .iter()
        .map(|event| match event {
            AgentEvent::AgentStart => "agent_start",
            AgentEvent::AgentEnd { .. } => "agent_end",
            AgentEvent::TurnStart => "turn_start",
            AgentEvent::TurnEnd { .. } => "turn_end",
            AgentEvent::MessageStart { .. } => "message_start",
            AgentEvent::MessageUpdate { .. } => "message_update",
            AgentEvent::MessageEnd { .. } => "message_end",
            AgentEvent::ToolExecutionStart { .. } => "tool_execution_start",
            AgentEvent::ToolExecutionUpdate { .. } => "tool_execution_update",
            AgentEvent::ToolExecutionEnd { .. } => "tool_execution_end",
        })
        .collect()
}

pub fn text(content: &[ContentBlock]) -> &str {
    let [ContentBlock::Text(text)] = content else {
        panic!("expected one text block, got {content:?}");
    };
    &text.text
}

pub fn tool_results(messages: &[Message]) -> Vec<&ToolResultMessage> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some(result.as_ref()),
            _ => None,
        })
        .collect()
}

pub fn calls(values: &[&str]) -> AssistantMessage {
    tool_response(
        values
            .iter()
            .enumerate()
            .map(|(index, value)| {
                ToolCall::new(
                    format!("tool-{}", index + 1),
                    "echo",
                    value_arguments(value),
                )
            })
            .collect(),
    )
}

pub fn tool_response(calls: Vec<ToolCall>) -> AssistantMessage {
    AssistantMessage {
        content: calls.into_iter().map(ContentBlock::ToolCall).collect(),
        stop_reason: StopReason::ToolUse,
        ..text_response("")
    }
}

pub fn done() -> AssistantMessage {
    text_response("done")
}

pub fn truncated_call() -> AssistantMessage {
    AssistantMessage {
        stop_reason: StopReason::Length,
        ..calls(&["hel"])
    }
}

/// Pi's MockAssistantStream sends only a terminal event with the complete message.
/// Keep that input shape here so lifecycle assertions need no event normalization.
pub struct MockStream {
    turns: Mutex<VecDeque<AssistantMessage>>,
    requests: Mutex<Vec<ProviderRequest>>,
}

impl MockStream {
    pub fn new(turns: impl IntoIterator<Item = AssistantMessage>) -> Arc<Self> {
        Arc::new(Self {
            turns: Mutex::new(turns.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
        })
    }

    pub fn requests(&self) -> Vec<ProviderRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn stream_fn(self: &Arc<Self>) -> StreamFn {
        StreamFn::new({
            let stream = Arc::clone(self);
            move |request, _context, _signal| {
                let stream = Arc::clone(&stream);
                async move {
                    stream.requests.lock().unwrap().push(request);
                    let message = stream
                        .turns
                        .lock()
                        .unwrap()
                        .pop_front()
                        .expect("unexpected provider request");
                    Ok(message.into())
                }
            }
        })
    }
}

#[derive(Default)]
pub struct RecordingEvents(Mutex<Vec<AgentEvent>>);

impl RecordingEvents {
    pub fn snapshot(&self) -> Vec<AgentEvent> {
        self.0.lock().unwrap().clone()
    }
}

#[async_trait]
impl AgentEventSink for RecordingEvents {
    async fn emit(
        &self,
        event: AgentEvent,
        _signal: AbortSignal,
    ) -> Result<AgentEvent, EventError> {
        self.0.lock().unwrap().push(event.clone());
        Ok(event)
    }
}

pub struct TestLoop {
    pub context: AgentContext,
    pub config: AgentLoopConfig,
    pub services: AgentLoopServices,
    pub provider: Arc<MockStream>,
    pub events: Arc<RecordingEvents>,
}

impl TestLoop {
    pub fn new(
        turns: impl IntoIterator<Item = AssistantMessage>,
        tools: Vec<Arc<dyn Tool>>,
        mut plugins: Vec<Arc<dyn Plugin>>,
    ) -> Self {
        let active_tools = tools.iter().map(|tool| tool.spec().name).collect();
        plugins.insert(0, Arc::new(ToolsPlugin(tools)));
        let provider = MockStream::new(turns);
        let (plugins, provider_plugins, registries) = RegistriesBuilder::new()
            .register_plugin_sets(plugins, vec![])
            .unwrap();
        let events = Arc::new(RecordingEvents::default());
        Self {
            context: AgentContext {
                system_prompt: "You are helpful.".to_string(),
                messages: Vec::new(),
                active_tools,
            },
            config: AgentLoopConfig {
                prompt_state: None,
                stream_fn: Some(provider.stream_fn()),
                convert_to_llm: ConvertToLlm::new(|messages| async move {
                    messages
                        .into_iter()
                        .filter(|message| !matches!(message, Message::Custom(_)))
                        .collect()
                }),
                transform_context: None,
                provider_id: ProviderId::new("scripted"),
                model_id: ModelId::new("test"),
                thinking_level: ThinkingLevel::Off,
                thinking_budgets: None,
                block_images: false,
                tool_execution: ToolExecutionMode::default(),
                max_tool_iterations: Some(10),
                max_parallel_tools: 8,
                cwd: std::env::current_dir().unwrap(),
                session_id: None,
            },
            services: AgentLoopServices {
                default_stream_fn: None,
                generation: 1,
                registries: Arc::new(registries),
                plugins: Arc::new(plugins),
                provider_plugins: Arc::new(provider_plugins),
                queues: Arc::new(NoopMessageQueues),
                turn_control: Arc::new(NoopAgentTurnControl),
                telemetry: TelemetryContext::noop(),
                events: events.clone(),
            },
            provider,
            events,
        }
    }

    pub async fn run(&self, prompt: &str) -> AgentLoopOutcome {
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            run_agent_loop(
                RunId::new("agent-loop-test"),
                vec![user(prompt)],
                self.context.clone(),
                self.config.clone(),
                self.services.clone(),
                AbortHandle::new().1,
            ),
        )
        .await
        .expect("agent loop did not settle")
        .expect("agent loop failed");
        assert!(
            matches!(
                outcome.stop,
                AgentLoopStop::Completed | AgentLoopStop::TerminatedByTools
            ),
            "unexpected stop: {:?}",
            outcome.stop
        );
        assert!(matches!(
            self.events.snapshot().last(),
            Some(AgentEvent::AgentEnd { messages }) if messages == &outcome.new_messages
        ));
        outcome
    }

    pub async fn continue_run(&self) -> Result<AgentLoopOutcome, AgentLoopError> {
        tokio::time::timeout(
            Duration::from_secs(5),
            run_agent_loop_continue(
                RunId::new("agent-loop-continue-test"),
                self.context.clone(),
                self.config.clone(),
                self.services.clone(),
                AbortHandle::new().1,
            ),
        )
        .await
        .expect("agent loop continuation did not settle")
    }
}

struct ToolsPlugin(Vec<Arc<dyn Tool>>);

#[pi_plugin::plugin]
impl Plugin for ToolsPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("agent-loop-test-tools")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        for tool in &self.0 {
            context.register_tool(tool.clone())?;
        }
        Ok(())
    }
}

pub type ContextHook = dyn Fn(Vec<Message>) -> Vec<Message> + Send + Sync;
pub type BeforeToolHook = dyn Fn(ToolCallEvent) -> ToolCallPatch + Send + Sync;
pub type AfterToolHook = dyn Fn(ToolResultEvent) -> ToolResultPatch + Send + Sync;

#[derive(Default)]
pub struct Hooks {
    pub context: Option<Box<ContextHook>>,
    pub before: Option<Box<BeforeToolHook>>,
    pub after: Option<Box<AfterToolHook>>,
}

#[pi_plugin::plugin]
impl Plugin for Hooks {
    fn id(&self) -> PluginId {
        PluginId::new("agent-loop-test-hooks")
    }

    async fn context(
        &self,
        _context: AgentPluginContext,
        event: ContextEvent,
    ) -> Result<ContextPatch, PluginError> {
        Ok(ContextPatch {
            messages: self
                .context
                .as_ref()
                .map(|hook| hook(Arc::unwrap_or_clone(event.messages))),
        })
    }

    async fn tool_call(
        &self,
        _context: AgentPluginContext,
        event: ToolCallEvent,
    ) -> Result<ToolCallPatch, PluginError> {
        Ok(self
            .before
            .as_ref()
            .map_or_else(ToolCallPatch::default, |hook| hook(event)))
    }

    async fn tool_result(
        &self,
        _context: AgentPluginContext,
        event: ToolResultEvent,
    ) -> Result<ToolResultPatch, PluginError> {
        Ok(self
            .after
            .as_ref()
            .map_or_else(ToolResultPatch::default, |hook| hook(event)))
    }
}

#[derive(Default)]
pub struct ToolProbe {
    pub executions: Mutex<Vec<Arc<RawValue>>>,
    pub validations: Mutex<Vec<Arc<RawValue>>>,
    pub trace: Mutex<Vec<String>>,
    pub release_first: Notify,
}

pub struct EchoTool {
    pub name: &'static str,
    pub mode: ToolExecutionMode,
    pub probe: Arc<ToolProbe>,
    pub gated: bool,
    pub usage: Option<Usage>,
    pub terminate_values: Vec<&'static str>,
}

impl EchoTool {
    pub fn new(probe: &Arc<ToolProbe>) -> Self {
        Self {
            name: "echo",
            mode: ToolExecutionMode::default(),
            probe: probe.clone(),
            gated: false,
            usage: None,
            terminate_values: Vec::new(),
        }
    }
}

#[async_trait]
impl Tool for EchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: self.name.to_string(),
            label: self.name.to_string(),
            description: "Echo tool".to_string(),
            parameters: raw_json(
                r#"{"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}"#,
            ),
            execution_mode: self.mode,
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
        }
    }

    fn validate_arguments(&self, input: &Arc<RawValue>) -> Result<(), ToolError> {
        self.probe.validations.lock().unwrap().push(input.clone());
        string_value(input)
            .map(drop)
            .map_err(|_| ToolError::InvalidArguments("value must be a string".to_string()))
    }

    async fn execute(
        &self,
        _context: ToolContext,
        _id: ToolCallId,
        input: Arc<RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        self.probe.executions.lock().unwrap().push(input.clone());
        let value = scalar_value_text(&input)?;
        self.probe
            .trace
            .lock()
            .unwrap()
            .push(format!("start:{}:{value}", self.name));
        if self.gated && matches!(value.as_str(), "first" | "a") {
            self.probe.release_first.notified().await;
        }
        self.probe
            .trace
            .lock()
            .unwrap()
            .push(format!("end:{}:{value}", self.name));
        let mut result = ToolResult::text(format!("echoed: {value}"));
        result.details = Some(input);
        result.usage = self.usage.clone();
        result.terminate = self.terminate_values.contains(&value.as_str());
        Ok(result)
    }
}
