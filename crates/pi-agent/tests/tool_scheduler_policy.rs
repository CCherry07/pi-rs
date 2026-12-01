use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_agent::{AgentEventSink, EventError, ToolScheduler};
use pi_core::{
    AbortHandle, AbortSignal, AgentContext, AgentEvent, AssistantMessage, Message, ModelId,
    PluginId, ProviderId, RunId, StopReason, ToolCall, ToolExecutionMode, ToolResult, ToolSpec,
    Usage,
};
use pi_plugin::{
    AgentPluginContext, Plugin, PluginError, RegisterContext, RegistriesBuilder, Tool,
    ToolCallEvent, ToolCallPatch, ToolContext, ToolError, ToolResultEvent, ToolResultPatch,
    ToolUpdateSink,
};
use pi_test_support::raw_json;
use serde_json::value::RawValue;

type RecordedStages = Arc<Mutex<Vec<(&'static str, Vec<u8>)>>>;

struct ReplacementTool {
    stages: RecordedStages,
}

#[async_trait]
impl Tool for ReplacementTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: "replacement".into(),
            label: "replacement".into(),
            description: "replacement".into(),
            parameters: raw_json(r#"{"type":"object"}"#),
            execution_mode: ToolExecutionMode::Sequential,
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
        }
    }

    async fn prepare_arguments(
        &self,
        _context: &ToolContext,
        input: Arc<RawValue>,
    ) -> Result<Arc<RawValue>, ToolError> {
        self.stages
            .lock()
            .unwrap()
            .push(("prepare", input.get().as_bytes().to_vec()));
        Ok(raw_json(r#"{"stage":"prepared"}"#))
    }

    fn validate_arguments(&self, input: &Arc<RawValue>) -> Result<(), ToolError> {
        self.stages
            .lock()
            .unwrap()
            .push(("validate", input.get().as_bytes().to_vec()));
        if input.get().as_bytes() == br#"{"stage":"prepared"}"# {
            Ok(())
        } else {
            Err(ToolError::InvalidArguments(
                "only the prepared arguments are valid".into(),
            ))
        }
    }

    async fn execute(
        &self,
        _context: ToolContext,
        _tool_call_id: pi_core::ToolCallId,
        input: Arc<RawValue>,
        updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        self.stages
            .lock()
            .unwrap()
            .push(("execute", input.get().as_bytes().to_vec()));
        updates.send(pi_core::ToolUpdate {
            content: vec![pi_core::ContentBlock::Text(pi_core::TextContent::new(
                "progress",
            ))],
            details: None,
        })?;
        Ok(ToolResult::text("done"))
    }
}

struct ReplacementPlugin {
    tool: Arc<dyn Tool>,
    stages: RecordedStages,
}

#[pi_plugin::plugin]
impl Plugin for ReplacementPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("replacement-plugin")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_tool(Arc::clone(&self.tool))
    }

    async fn tool_call(
        &self,
        _context: AgentPluginContext,
        event: ToolCallEvent,
    ) -> Result<ToolCallPatch, PluginError> {
        self.stages
            .lock()
            .unwrap()
            .push(("tool_call", event.validated_args.get().as_bytes().to_vec()));
        Ok(ToolCallPatch {
            arguments: Some(raw_json(r#"["hook","replacement"]"#)),
            block: None,
        })
    }

    async fn tool_result(
        &self,
        _context: AgentPluginContext,
        event: ToolResultEvent,
    ) -> Result<ToolResultPatch, PluginError> {
        self.stages.lock().unwrap().push((
            "tool_result",
            event.validated_args.get().as_bytes().to_vec(),
        ));
        Ok(ToolResultPatch::default())
    }
}

#[derive(Default)]
struct ArgumentEvents(Mutex<Vec<(&'static str, Vec<u8>)>>);

#[async_trait]
impl AgentEventSink for ArgumentEvents {
    async fn emit(
        &self,
        event: AgentEvent,
        _signal: AbortSignal,
    ) -> Result<AgentEvent, EventError> {
        match &event {
            AgentEvent::ToolExecutionStart { args, .. } => self
                .0
                .lock()
                .unwrap()
                .push(("start", args.get().as_bytes().to_vec())),
            AgentEvent::ToolExecutionUpdate { args, .. } => self
                .0
                .lock()
                .unwrap()
                .push(("update", args.get().as_bytes().to_vec())),
            _ => {}
        }
        Ok(event)
    }
}

fn assistant() -> AssistantMessage {
    AssistantMessage {
        duration_ms: None,
        thinking_level: None,
        content: Vec::new(),
        api: "test".into(),
        provider: ProviderId::new("test"),
        model: ModelId::new("test"),
        provider_thinking_level: None,
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: Usage::default(),
        stop_reason: StopReason::ToolUse,
        error_message: None,
        deferred: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp_ms: 1,
    }
}

fn context() -> Arc<AgentContext> {
    Arc::new(AgentContext {
        system_prompt: "test".into(),
        messages: vec![Message::assistant(assistant())],
        active_tools: vec!["replacement".into()],
    })
}

#[tokio::test]
async fn hook_replacement_executes_without_second_validation_and_observers_keep_original_args() {
    let stages = Arc::new(Mutex::new(Vec::new()));
    let tool: Arc<dyn Tool> = Arc::new(ReplacementTool {
        stages: Arc::clone(&stages),
    });
    let plugins: Vec<Arc<dyn Plugin>> = vec![Arc::new(ReplacementPlugin {
        tool,
        stages: Arc::clone(&stages),
    })];
    let (plugins, registries) = RegistriesBuilder::new().register_plugins(plugins).unwrap();
    let scheduler = ToolScheduler::new(
        Arc::new(registries),
        Arc::new(plugins),
        PathBuf::from("."),
        8,
    );
    let events = Arc::new(ArgumentEvents::default());
    let (_abort, signal) = AbortHandle::new();

    let outcome = scheduler
        .execute_batch(
            &RunId::new("replacement"),
            &assistant(),
            context(),
            vec![ToolCall::new(
                "call-1",
                "replacement",
                raw_json(r#"{"stage":"original"}"#),
            )],
            ToolExecutionMode::Sequential,
            signal,
            events.clone(),
            1,
        )
        .await
        .unwrap();

    assert!(!outcome.messages[0].is_error);
    assert_eq!(
        *stages.lock().unwrap(),
        [
            ("prepare", br#"{"stage":"original"}"#.to_vec()),
            ("validate", br#"{"stage":"prepared"}"#.to_vec()),
            ("tool_call", br#"{"stage":"prepared"}"#.to_vec()),
            ("execute", br#"["hook","replacement"]"#.to_vec()),
            ("tool_result", br#"["hook","replacement"]"#.to_vec()),
        ]
    );
    assert_eq!(
        *events.0.lock().unwrap(),
        [
            ("start", br#"{"stage":"original"}"#.to_vec()),
            ("update", br#"{"stage":"original"}"#.to_vec()),
        ]
    );
}
