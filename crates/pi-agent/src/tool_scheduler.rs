use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use futures::stream::{FuturesUnordered, StreamExt};
use pi_core::{
    AbortSignal, AgentContext, AgentEvent, AssistantMessage, Message, RunId, ToolCall,
    ToolExecutionMode, ToolResult, ToolResultMessage,
};
use pi_plugin::{
    FrozenRegistries, PluginDriver, Tool, ToolCallEvent, ToolContext, ToolResultEvent,
    ToolUpdateSink,
};

use crate::AgentEventSink;

mod nested;

use nested::{InvocationLifetime, InvocationNestedExecutor};

#[derive(Debug, thiserror::Error)]
pub enum SchedulerError {
    #[error("event dispatch failed: {0}")]
    Event(String),
}

/// Pi's scheduler-generated failure, not a default for tool-owned results.
/// Missing, null and empty details returned by a tool remain distinct.
fn failed_tool_result(message: impl Into<String>) -> ToolResult {
    ToolResult {
        details: Some(pi_core::json::parse_raw_value(b"{}").expect("static JSON is valid")),
        ..ToolResult::error(message)
    }
}

pub struct ExecutedToolBatch {
    pub messages: Vec<ToolResultMessage>,
    pub terminate: bool,
}

enum PreparedToolCall {
    Ready {
        source_index: usize,
        call: ToolCall,
        tool: Arc<dyn Tool>,
        context: ToolContext,
        args: Arc<serde_json::value::RawValue>,
        lifetime: InvocationLifetime,
    },
    Immediate {
        source_index: usize,
        call: ToolCall,
        result: ToolResult,
    },
}

struct FinalizedToolCall {
    source_index: usize,
    call: ToolCall,
    result: ToolResult,
    duration_ms: Option<u64>,
}

#[derive(Clone)]
pub struct ToolScheduler {
    registries: Arc<FrozenRegistries>,
    plugins: Arc<PluginDriver>,
    cwd: PathBuf,
    max_parallel_tools: usize,
    nested_gate: Arc<tokio::sync::RwLock<()>>,
    parent_call_id: Option<pi_core::ToolCallId>,
    sequential_nested: bool,
    nested_catalog: Option<Arc<Vec<pi_plugin::ToolInfo>>>,
    nested_assistant: Option<Arc<AssistantMessage>>,
}

impl ToolScheduler {
    pub fn new(
        registries: Arc<FrozenRegistries>,
        plugins: Arc<PluginDriver>,
        cwd: PathBuf,
        max_parallel_tools: usize,
    ) -> Self {
        Self {
            registries,
            plugins,
            cwd,
            max_parallel_tools: max_parallel_tools.max(1),
            nested_gate: Arc::new(tokio::sync::RwLock::with_max_readers(
                (),
                max_parallel_tools.clamp(1, (u32::MAX >> 3) as usize) as u32,
            )),
            parent_call_id: None,
            sequential_nested: false,
            nested_catalog: None,
            nested_assistant: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn execute_batch(
        &self,
        run_id: &RunId,
        assistant: &AssistantMessage,
        context: Arc<AgentContext>,
        calls: Vec<ToolCall>,
        mode: ToolExecutionMode,
        signal: AbortSignal,
        events: Arc<dyn AgentEventSink>,
        timestamp_ms: i64,
    ) -> Result<ExecutedToolBatch, SchedulerError> {
        let force_sequential = mode == ToolExecutionMode::Sequential
            || calls.iter().any(|call| {
                self.registries
                    .tool(&call.name)
                    .is_some_and(|tool| tool.spec().execution_mode == ToolExecutionMode::Sequential)
            });

        let scheduler = Self {
            sequential_nested: mode == ToolExecutionMode::Sequential,
            nested_catalog: Some(Arc::new(
                self.registries.nested_tools(&context.active_tools),
            )),
            nested_assistant: Some(Arc::new(assistant.clone())),
            ..self.clone()
        };

        if force_sequential {
            scheduler
                .execute_sequential(
                    run_id,
                    assistant,
                    &context,
                    calls,
                    signal,
                    events,
                    timestamp_ms,
                )
                .await
        } else {
            scheduler
                .execute_parallel(
                    run_id,
                    assistant,
                    &context,
                    calls,
                    signal,
                    events,
                    timestamp_ms,
                )
                .await
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_sequential(
        &self,
        run_id: &RunId,
        assistant: &AssistantMessage,
        context: &Arc<AgentContext>,
        calls: Vec<ToolCall>,
        signal: AbortSignal,
        events: Arc<dyn AgentEventSink>,
        timestamp_ms: i64,
    ) -> Result<ExecutedToolBatch, SchedulerError> {
        let mut messages = Vec::with_capacity(calls.len());
        let mut all_terminate = !calls.is_empty();
        let mut discovery_active = context.active_tools.clone();

        for (source_index, call) in calls.into_iter().enumerate() {
            self.emit_start(&call, &signal, Arc::clone(&events)).await?;
            let prepared = self
                .prepare_call(
                    run_id,
                    assistant,
                    context,
                    &discovery_active,
                    source_index,
                    call,
                    &signal,
                    Arc::clone(&events),
                )
                .await;
            let finalized = self
                .execute_prepared(
                    run_id,
                    assistant,
                    context,
                    prepared,
                    &signal,
                    Arc::clone(&events),
                )
                .await;
            self.emit_end(&finalized, &signal, Arc::clone(&events))
                .await?;
            all_terminate &= finalized.result.terminate;
            let message = self
                .emit_result_message(&finalized, &signal, Arc::clone(&events), timestamp_ms)
                .await?;
            if !message.is_error
                && let Some(names) = &message.added_tool_names
            {
                discovery_active.extend(self.registries.tool_additions(names, &discovery_active));
            }
            messages.push(message);

            if signal.is_aborted() {
                break;
            }
        }

        Ok(ExecutedToolBatch {
            terminate: !messages.is_empty() && all_terminate,
            messages,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_parallel(
        &self,
        run_id: &RunId,
        assistant: &AssistantMessage,
        context: &Arc<AgentContext>,
        calls: Vec<ToolCall>,
        signal: AbortSignal,
        events: Arc<dyn AgentEventSink>,
        timestamp_ms: i64,
    ) -> Result<ExecutedToolBatch, SchedulerError> {
        let call_count = calls.len();
        let mut outcomes: Vec<Option<FinalizedToolCall>> = (0..call_count).map(|_| None).collect();
        let mut prepared_ready = Vec::with_capacity(call_count);

        // Pi prepares calls in source order. Immediate outcomes are finalized
        // during that pass, while executable calls do not start until every
        // preceding call has finished preparation.
        for (source_index, call) in calls.into_iter().enumerate() {
            self.emit_start(&call, &signal, Arc::clone(&events)).await?;
            let prepared = self
                .prepare_call(
                    run_id,
                    assistant,
                    context,
                    &context.active_tools,
                    source_index,
                    call,
                    &signal,
                    Arc::clone(&events),
                )
                .await;
            match prepared {
                immediate @ PreparedToolCall::Immediate { .. } => {
                    let finalized = self
                        .execute_prepared(
                            run_id,
                            assistant,
                            context,
                            immediate,
                            &signal,
                            Arc::clone(&events),
                        )
                        .await;
                    self.emit_end(&finalized, &signal, Arc::clone(&events))
                        .await?;
                    let index = finalized.source_index;
                    outcomes[index] = Some(finalized);
                }
                ready @ PreparedToolCall::Ready { .. } => prepared_ready.push(ready),
            }

            if signal.is_aborted() {
                break;
            }
        }

        // FuturesUnordered preserves completion-order end events. The indexed
        // outcome slots below restore source order for transcript messages.
        let mut ready = FuturesUnordered::new();
        for prepared in prepared_ready {
            ready.push(self.execute_prepared(
                run_id,
                assistant,
                context,
                prepared,
                &signal,
                Arc::clone(&events),
            ));
            if ready.len() >= self.max_parallel_tools
                && let Some(finalized) = ready.next().await
            {
                self.emit_end(&finalized, &signal, Arc::clone(&events))
                    .await?;
                let index = finalized.source_index;
                outcomes[index] = Some(finalized);
            }
        }
        while let Some(finalized) = ready.next().await {
            self.emit_end(&finalized, &signal, Arc::clone(&events))
                .await?;
            let index = finalized.source_index;
            outcomes[index] = Some(finalized);
        }

        let mut messages = Vec::with_capacity(outcomes.len());
        let mut all_terminate = !outcomes.is_empty();
        for finalized in outcomes.into_iter().flatten() {
            all_terminate &= finalized.result.terminate;
            messages.push(
                self.emit_result_message(&finalized, &signal, Arc::clone(&events), timestamp_ms)
                    .await?,
            );
        }

        Ok(ExecutedToolBatch {
            messages,
            terminate: !call_count.eq(&0) && all_terminate,
        })
    }

    async fn emit_start(
        &self,
        call: &ToolCall,
        signal: &AbortSignal,
        events: Arc<dyn AgentEventSink>,
    ) -> Result<(), SchedulerError> {
        events
            .emit(
                AgentEvent::ToolExecutionStart {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    args: call.arguments.clone(),
                },
                signal.clone(),
            )
            .await
            .map(|_| ())
            .map_err(|error| SchedulerError::Event(error.to_string()))
    }

    async fn emit_result_message(
        &self,
        finalized: &FinalizedToolCall,
        signal: &AbortSignal,
        events: Arc<dyn AgentEventSink>,
        timestamp_ms: i64,
    ) -> Result<ToolResultMessage, SchedulerError> {
        let message = ToolResultMessage {
            duration_ms: finalized.duration_ms,
            tool_call_id: finalized.call.id.clone(),
            tool_name: finalized.call.name.clone(),
            content: finalized.result.content.clone(),
            details: finalized.result.details.clone(),
            usage: finalized.result.usage.clone(),
            added_tool_names: finalized
                .result
                .added_tool_names
                .clone()
                .filter(|names| !names.is_empty()),
            is_error: finalized.result.is_error,
            timestamp_ms,
        };
        events
            .emit(
                AgentEvent::MessageStart {
                    message: Message::tool_result(message.clone()),
                },
                signal.clone(),
            )
            .await
            .map_err(|error| SchedulerError::Event(error.to_string()))?;
        let event = events
            .emit(
                AgentEvent::MessageEnd {
                    message: Message::tool_result(message),
                },
                signal.clone(),
            )
            .await
            .map_err(|error| SchedulerError::Event(error.to_string()))?;
        let AgentEvent::MessageEnd {
            message: Message::ToolResult(message),
        } = event
        else {
            return Err(SchedulerError::Event(
                "message_end changed a tool-result event role".to_string(),
            ));
        };
        Ok(Arc::unwrap_or_clone(message))
    }

    #[allow(clippy::too_many_arguments)]
    async fn prepare_call(
        &self,
        run_id: &RunId,
        assistant: &AssistantMessage,
        context: &Arc<AgentContext>,
        discovery_active: &[String],
        source_index: usize,
        call: ToolCall,
        signal: &AbortSignal,
        events: Arc<dyn AgentEventSink>,
    ) -> PreparedToolCall {
        if signal.is_aborted() {
            return PreparedToolCall::Immediate {
                source_index,
                call,
                result: failed_tool_result("Operation aborted"),
            };
        }

        let Some(tool) = self.registries.tool(&call.name) else {
            let name = call.name.clone();
            return PreparedToolCall::Immediate {
                source_index,
                call,
                result: failed_tool_result(format!("Tool {name} not found")),
            };
        };

        let lifetime = InvocationLifetime::new();
        let mut tool_context = ToolContext::with_plugin_context(
            self.cwd.clone(),
            lifetime.signal(),
            self.plugins.context_parts(),
        )
        .with_run_id(run_id.clone())
        .with_discoverable_tools(self.registries.discoverable_tools(discovery_active));
        // The first slice supports a model-issued compositor calling ordinary
        // tools. Further nesting needs an explicit reentrant scheduling model;
        // it must never silently bypass a sequential tool's exclusive lease.
        if self.parent_call_id.is_none() {
            let nested_tools = self.nested_catalog.clone().unwrap_or_default();
            let executor = InvocationNestedExecutor::new(
                self.clone(),
                run_id.clone(),
                self.nested_assistant
                    .clone()
                    .unwrap_or_else(|| Arc::new(assistant.clone())),
                Arc::clone(context),
                call.clone(),
                signal.clone(),
                &lifetime,
                events,
                Arc::clone(&nested_tools),
            );
            tool_context = tool_context.with_nested_executor(nested_tools, Arc::new(executor));
        }
        let raw_args = call.arguments.clone();
        let prepared = tokio::select! {
            biased;
            () = signal.wait() => Err(pi_plugin::ToolError::Aborted),
            outcome = pi_plugin::catch_async_unwind(|| tool.prepare_arguments(&tool_context, raw_args)) => {
                match outcome {
                    Ok(args) => args,
                    Err(panic_msg) => Err(pi_plugin::ToolError::Execution(format!(
                        "Tool {} panicked during argument preparation: {panic_msg}",
                        call.name
                    ))),
                }
            }
        };
        let args = match prepared {
            Ok(args) => args,
            Err(error) => {
                lifetime.settle().await;
                return PreparedToolCall::Immediate {
                    source_index,
                    call,
                    result: failed_tool_result(error.to_string()),
                };
            }
        };
        let validation = pi_plugin::catch_sync_unwind(|| tool.validate_arguments(&args))
            .map_err(|panic_msg| {
                pi_plugin::ToolError::Execution(format!(
                    "Tool {} panicked during argument validation: {panic_msg}",
                    call.name
                ))
            })
            .and_then(|res| res);
        if let Err(error) = validation {
            lifetime.settle().await;
            return PreparedToolCall::Immediate {
                source_index,
                call,
                result: failed_tool_result(error.to_string()),
            };
        }

        let event = ToolCallEvent {
            assistant_message: assistant.clone(),
            tool_call: call.clone(),
            validated_args: args.clone(),
            context: Arc::clone(context),
            parent_tool_call_id: self.parent_call_id.clone(),
        };
        let hook = tokio::select! {
            biased;
            () = signal.wait() => {
                lifetime.settle().await;
                return PreparedToolCall::Immediate {
                    source_index,
                    call,
                    result: failed_tool_result("Operation aborted"),
                };
            },
            hook = self.plugins.tool_call(run_id, &self.cwd, signal, event) => hook,
        };
        match hook {
            Ok(patch) => {
                // Pi validates prepared provider arguments once, before the
                // hook. Hook-owned replacements go directly to execution.
                let patched_args = patch.arguments.unwrap_or(args);
                if let Some(block) = patch.block {
                    let mut result = failed_tool_result(block.reason);
                    result.terminate = block.terminate;
                    lifetime.settle().await;
                    PreparedToolCall::Immediate {
                        source_index,
                        call,
                        result,
                    }
                } else {
                    PreparedToolCall::Ready {
                        source_index,
                        call,
                        tool,
                        context: tool_context,
                        args: patched_args,
                        lifetime,
                    }
                }
            }
            Err(error) => {
                lifetime.settle().await;
                PreparedToolCall::Immediate {
                    source_index,
                    call,
                    result: failed_tool_result(format!(
                        "Extension failed, blocking execution: {error}"
                    )),
                }
            }
        }
    }

    async fn execute_prepared(
        &self,
        run_id: &RunId,
        assistant: &AssistantMessage,
        context: &Arc<AgentContext>,
        prepared: PreparedToolCall,
        signal: &AbortSignal,
        events: Arc<dyn AgentEventSink>,
    ) -> FinalizedToolCall {
        let (source_index, call, args, mut result, run_after_hook, interrupted, duration_ms) =
            match prepared {
                PreparedToolCall::Immediate {
                    source_index,
                    call,
                    result,
                } => (
                    source_index,
                    call,
                    pi_core::json::parse_raw_value(b"{}").expect("static JSON is valid"),
                    result,
                    false,
                    false,
                    None,
                ),
                PreparedToolCall::Ready {
                    source_index,
                    call,
                    tool,
                    context,
                    args,
                    lifetime,
                } => {
                    let (updates, mut update_receiver) = ToolUpdateSink::channel();
                    let started_at = Instant::now();
                    let call_id = call.id.clone();
                    let exec_args = args.clone();
                    let tool_ref = &tool;
                    let mut execution = Box::pin(pi_plugin::catch_async_unwind(move || {
                        tool_ref.execute(context, call_id, exec_args, updates)
                    }));
                    let mut updates_open = true;
                    let mut interrupted = false;

                    let mut result = loop {
                        tokio::select! {
                            biased;
                            () = signal.wait() => {
                                interrupted = true;
                                break failed_tool_result("Operation aborted");
                            }
                            update = update_receiver.recv(), if updates_open => {
                                if let Some(update) = update {
                                    Self::emit_update(&events, signal, &call, update).await;
                                } else {
                                    // A tool may move/drop its sink before returning. A closed
                                    // biased branch must not starve the execution future.
                                    updates_open = false;
                                }
                            }
                            executed = &mut execution => {
                                break match executed {
                                    Ok(Ok(result)) => result,
                                    Ok(Err(error)) => failed_tool_result(error.to_string()),
                                    Err(panic_msg) => failed_tool_result(format!(
                                        "Tool {} panicked: {panic_msg}",
                                        call.name
                                    )),
                                };
                            }
                        }
                    };
                    // Match Pi's rounded execution-only duration: preparation and result
                    // hooks are outside it, as are updates drained after the tool settles.
                    let duration_ms =
                        u64::try_from((started_at.elapsed().as_nanos() + 500_000) / 1_000_000)
                            .unwrap_or(u64::MAX);
                    // A cancelled compositor may own futures awaiting nested
                    // calls. Drop it first, then finish those tracked pipelines
                    // before the parent's result hook and terminal end event.
                    lifetime.close();
                    drop(execution);
                    let nested_usage = lifetime.settle().await;
                    if interrupted {
                        result.usage = nested_usage;
                    }
                    // Dropping the execution future closes its update sink. Drain
                    // updates accepted before settlement; sends after settlement fail
                    // and are ignored by ToolUpdateSink.
                    while let Ok(update) = update_receiver.try_recv() {
                        Self::emit_update(&events, signal, &call, update).await;
                    }
                    // Retained contexts and unawaited nested calls lose their
                    // capability as soon as the owning tool settles.
                    drop(lifetime);
                    (
                        source_index,
                        call,
                        args,
                        result,
                        true,
                        interrupted,
                        Some(duration_ms),
                    )
                }
            };

        if run_after_hook {
            result = self
                .plugins
                .tool_result(
                    run_id,
                    &self.cwd,
                    signal,
                    ToolResultEvent {
                        assistant_message: assistant.clone(),
                        tool_call: call.clone(),
                        validated_args: args,
                        result,
                        context: Arc::clone(context),
                        interrupted,
                        parent_tool_call_id: self.parent_call_id.clone(),
                    },
                )
                .await
                .unwrap_or_else(|error| {
                    failed_tool_result(format!(
                        "Extension failed while finalizing tool result: {error}"
                    ))
                });
        }

        FinalizedToolCall {
            source_index,
            call,
            result,
            duration_ms,
        }
    }

    async fn emit_update(
        events: &Arc<dyn AgentEventSink>,
        signal: &AbortSignal,
        call: &ToolCall,
        update: pi_core::ToolUpdate,
    ) {
        let partial_result = ToolResult {
            structured_content: None,
            content: update.content,
            details: update.details,
            usage: None,
            added_tool_names: None,
            is_error: false,
            terminate: false,
        };
        let _ = events
            .emit(
                AgentEvent::ToolExecutionUpdate {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    args: call.arguments.clone(),
                    partial_result,
                },
                signal.clone(),
            )
            .await;
    }

    async fn emit_end(
        &self,
        finalized: &FinalizedToolCall,
        signal: &AbortSignal,
        events: Arc<dyn AgentEventSink>,
    ) -> Result<(), SchedulerError> {
        events
            .emit(
                AgentEvent::ToolExecutionEnd {
                    tool_call_id: finalized.call.id.clone(),
                    tool_name: finalized.call.name.clone(),
                    result: finalized.result.clone(),
                    is_error: finalized.result.is_error,
                    duration_ms: finalized.duration_ms,
                },
                signal.clone(),
            )
            .await
            .map(|_| ())
            .map_err(|error| SchedulerError::Event(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use pi_core::{AbortHandle, ModelId, PluginId, ProviderId, StopReason, ToolSpec, Usage};
    use pi_plugin::{
        AgentPluginContext, Plugin, PluginError, RegisterContext, RegistriesBuilder, ToolCallEvent,
        ToolError, ToolResultEvent, ToolResultPatch,
    };
    use pi_test_support::{RawValueExt, raw_json};
    use serde_json::value::RawValue;

    use super::*;

    fn option_document_wire_eq(
        left: &Option<Arc<RawValue>>,
        right: &Option<Arc<RawValue>>,
    ) -> bool {
        match (left, right) {
            (Some(left), Some(right)) => left.wire_eq(right),
            (None, None) => true,
            _ => false,
        }
    }

    struct RecordingTool {
        name: &'static str,
        log: Arc<Mutex<Vec<String>>>,
        added_tool_names: Option<Vec<String>>,
    }

    #[async_trait]
    impl Tool for RecordingTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                output_schema: None,
                constrained_sampling: None,
                name: self.name.to_string(),
                label: self.name.to_string(),
                description: self.name.to_string(),
                parameters: raw_json(r#"{"type":"object"}"#),
                execution_mode: ToolExecutionMode::Parallel,
                prompt_snippet: None,
                prompt_guidelines: Vec::new(),
            }
        }

        async fn execute(
            &self,
            _context: ToolContext,
            tool_call_id: pi_core::ToolCallId,
            _input: Arc<RawValue>,
            _updates: ToolUpdateSink,
        ) -> Result<ToolResult, ToolError> {
            self.log
                .lock()
                .unwrap()
                .push(format!("execute:{tool_call_id}"));
            let mut result = ToolResult::text(self.name);
            result.added_tool_names.clone_from(&self.added_tool_names);
            Ok(result)
        }
    }

    struct RecordingPlugin {
        tools: Vec<Arc<dyn Tool>>,
        log: Arc<Mutex<Vec<String>>>,
        patched_added_tool_names: Option<Vec<String>>,
        observed_contexts: Option<Arc<Mutex<Vec<Arc<AgentContext>>>>>,
    }

    struct DelayedTool {
        name: &'static str,
        delay: Duration,
        log: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl Tool for DelayedTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                output_schema: None,
                constrained_sampling: None,
                name: self.name.to_string(),
                label: self.name.to_string(),
                description: self.name.to_string(),
                parameters: raw_json(r#"{"type":"object"}"#),
                execution_mode: ToolExecutionMode::Parallel,
                prompt_snippet: None,
                prompt_guidelines: Vec::new(),
            }
        }

        async fn execute(
            &self,
            _context: ToolContext,
            tool_call_id: pi_core::ToolCallId,
            _input: Arc<RawValue>,
            _updates: ToolUpdateSink,
        ) -> Result<ToolResult, ToolError> {
            tokio::time::sleep(self.delay).await;
            self.log
                .lock()
                .unwrap()
                .push(format!("execute:{tool_call_id}"));
            Ok(ToolResult::text(self.name))
        }
    }

    #[pi_plugin::plugin]
    impl Plugin for RecordingPlugin {
        fn id(&self) -> PluginId {
            PluginId::new("recording")
        }

        fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
            for tool in &self.tools {
                context.register_tool(Arc::clone(tool))?;
            }
            Ok(())
        }

        async fn tool_call(
            &self,
            _context: AgentPluginContext,
            event: ToolCallEvent,
        ) -> Result<pi_plugin::ToolCallPatch, PluginError> {
            if let Some(observed) = &self.observed_contexts {
                observed.lock().unwrap().push(Arc::clone(&event.context));
            }
            self.log
                .lock()
                .unwrap()
                .push(format!("prepare:{}", event.tool_call.id));
            Ok(pi_plugin::ToolCallPatch::default())
        }

        async fn tool_result(
            &self,
            _context: AgentPluginContext,
            event: ToolResultEvent,
        ) -> Result<ToolResultPatch, PluginError> {
            if let Some(observed) = &self.observed_contexts {
                observed.lock().unwrap().push(Arc::clone(&event.context));
            }
            self.log
                .lock()
                .unwrap()
                .push(format!("finalize:{}", event.tool_call.id));
            Ok(ToolResultPatch {
                added_tool_names: self.patched_added_tool_names.clone(),
                ..ToolResultPatch::default()
            })
        }
    }

    struct RecordingEvents {
        log: Arc<Mutex<Vec<String>>>,
        abort_after_result: Option<pi_core::AbortHandle>,
    }

    #[async_trait]
    impl AgentEventSink for RecordingEvents {
        async fn emit(
            &self,
            event: AgentEvent,
            _signal: AbortSignal,
        ) -> Result<AgentEvent, crate::EventError> {
            let entry = match &event {
                AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                    Some(format!("start:{tool_call_id}"))
                }
                AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                    Some(format!("end:{tool_call_id}"))
                }
                AgentEvent::MessageStart {
                    message: Message::ToolResult(message),
                } => Some(format!("message_start:{}", message.tool_call_id)),
                AgentEvent::MessageEnd {
                    message: Message::ToolResult(message),
                } => {
                    if let Some(handle) = &self.abort_after_result {
                        handle.abort();
                    }
                    Some(format!("message_end:{}", message.tool_call_id))
                }
                _ => None,
            };
            if let Some(entry) = entry {
                self.log.lock().unwrap().push(entry);
            }
            Ok(event)
        }
    }

    pub(super) fn assistant() -> AssistantMessage {
        AssistantMessage {
            duration_ms: None,
            thinking_level: None,
            content: Vec::new(),
            api: "test".to_string(),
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
            system_prompt: "test system prompt".to_string(),
            messages: vec![Message::assistant(assistant())],
            active_tools: vec!["one".to_string(), "two".to_string()],
        })
    }

    fn scheduler(log: Arc<Mutex<Vec<String>>>) -> ToolScheduler {
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(RecordingTool {
                name: "one",
                log: Arc::clone(&log),
                added_tool_names: None,
            }),
            Arc::new(RecordingTool {
                name: "two",
                log: Arc::clone(&log),
                added_tool_names: None,
            }),
        ];
        let plugins: Vec<Arc<dyn Plugin>> = vec![Arc::new(RecordingPlugin {
            tools,
            log: Arc::clone(&log),
            patched_added_tool_names: None,
            observed_contexts: None,
        })];
        let (plugins, registries) = RegistriesBuilder::new().register_plugins(plugins).unwrap();
        ToolScheduler::new(
            Arc::new(registries),
            Arc::new(plugins),
            PathBuf::from("."),
            8,
        )
    }

    #[tokio::test]
    async fn only_executed_tools_have_a_duration_in_result_messages() {
        struct Blocker;
        #[pi_plugin::plugin]
        impl Plugin for Blocker {
            fn id(&self) -> PluginId {
                PluginId::new("duration-blocker")
            }
            async fn tool_call(
                &self,
                _: AgentPluginContext,
                event: ToolCallEvent,
            ) -> Result<pi_plugin::ToolCallPatch, PluginError> {
                Ok(pi_plugin::ToolCallPatch {
                    block: (event.tool_call.id.as_str() == "blocked").then(|| {
                        pi_plugin::ToolCallBlock {
                            reason: "blocked by fixture".into(),
                            terminate: false,
                        }
                    }),
                    ..Default::default()
                })
            }
        }
        type RecordedEnd = (String, Option<u64>, Option<Arc<RawValue>>);
        #[derive(Default)]
        struct EndEvents(Mutex<Vec<RecordedEnd>>);
        #[async_trait]
        impl AgentEventSink for EndEvents {
            async fn emit(
                &self,
                event: AgentEvent,
                _: AbortSignal,
            ) -> Result<AgentEvent, crate::EventError> {
                if let AgentEvent::ToolExecutionEnd {
                    tool_call_id,
                    duration_ms,
                    result,
                    ..
                } = &event
                {
                    self.0.lock().unwrap().push((
                        tool_call_id.to_string(),
                        *duration_ms,
                        result.details.clone(),
                    ));
                }
                Ok(event)
            }
        }
        for mode in [ToolExecutionMode::Sequential, ToolExecutionMode::Parallel] {
            let (plugins, registries) = RegistriesBuilder::new()
                .register_plugins(vec![
                    Arc::new(pi_test_support::TestToolsPlugin::new()),
                    Arc::new(Blocker),
                ])
                .unwrap();
            let scheduler = ToolScheduler::new(
                Arc::new(registries),
                Arc::new(plugins),
                PathBuf::from("."),
                8,
            );
            let mut context = Arc::unwrap_or_clone(context());
            context.active_tools = vec!["echo".into(), "fail".into()];
            let context = Arc::new(context);
            let events = Arc::new(EndEvents::default());
            let (_abort, signal) = AbortHandle::new();
            let result = scheduler
                .execute_batch(
                    &RunId::new("durations"),
                    &assistant(),
                    context.clone(),
                    vec![
                        ToolCall::new("success", "echo", raw_json(r#"{"text":"ok"}"#)),
                        ToolCall::new("throws", "fail", raw_json("{}")),
                        ToolCall::new("missing", "missing", raw_json("{}")),
                        ToolCall::new("invalid", "echo", raw_json("null")),
                        ToolCall::new("blocked", "echo", raw_json("{}")),
                    ],
                    mode,
                    signal,
                    events.clone(),
                    1,
                )
                .await
                .unwrap();
            let durations: Vec<_> = result
                .messages
                .iter()
                .map(|message| message.duration_ms.is_some())
                .collect();
            assert_eq!(durations, [true, true, false, false, false]);
            assert!(
                result.messages[0].details.is_none(),
                "tool-owned absence is unchanged"
            );
            for message in &result.messages[1..] {
                assert!(
                    message
                        .details
                        .as_ref()
                        .is_some_and(|details| details.wire_eq(&raw_json("{}"))),
                    "scheduler-generated error {} has Pi's empty details",
                    message.tool_call_id
                );
            }
            {
                let ends = events.0.lock().unwrap();
                assert_eq!(ends.len(), result.messages.len());
                for message in &result.messages {
                    let (_, duration, details) = ends
                        .iter()
                        .find(|(id, _, _)| id == message.tool_call_id.as_str())
                        .unwrap();
                    assert_eq!(*duration, message.duration_ms);
                    assert!(option_document_wire_eq(details, &message.details));
                }
            }
            let (abort, signal) = AbortHandle::new();
            abort.abort();
            let cancelled = scheduler
                .execute_batch(
                    &RunId::new("cancelled"),
                    &assistant(),
                    context,
                    vec![ToolCall::new("cancelled", "echo", raw_json("{}"))],
                    mode,
                    signal,
                    events,
                    1,
                )
                .await
                .unwrap();
            assert_eq!(cancelled.messages.len(), 1);
            assert_eq!(cancelled.messages[0].duration_ms, None);
            assert!(
                cancelled.messages[0]
                    .details
                    .as_ref()
                    .is_some_and(|details| details.wire_eq(&raw_json("{}")))
            );
        }
    }

    #[tokio::test]
    async fn sequential_calls_complete_the_full_lifecycle_before_starting_the_next() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let scheduler = scheduler(Arc::clone(&log));
        let (_abort, signal) = AbortHandle::new();
        let events: Arc<dyn AgentEventSink> = Arc::new(RecordingEvents {
            log: Arc::clone(&log),
            abort_after_result: None,
        });

        scheduler
            .execute_batch(
                &RunId::new("run"),
                &assistant(),
                context(),
                vec![
                    ToolCall::new("call-1", "one", raw_json("{}")),
                    ToolCall::new("call-2", "two", raw_json("{}")),
                ],
                ToolExecutionMode::Sequential,
                signal,
                events,
                1,
            )
            .await
            .unwrap();

        assert_eq!(
            *log.lock().unwrap(),
            [
                "start:call-1",
                "prepare:call-1",
                "execute:call-1",
                "finalize:call-1",
                "end:call-1",
                "message_start:call-1",
                "message_end:call-1",
                "start:call-2",
                "prepare:call-2",
                "execute:call-2",
                "finalize:call-2",
                "end:call-2",
                "message_start:call-2",
                "message_end:call-2",
            ]
        );
    }

    #[tokio::test]
    async fn sequential_abort_after_a_result_does_not_start_remaining_calls() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let scheduler = scheduler(Arc::clone(&log));
        let (abort, signal) = AbortHandle::new();
        let events: Arc<dyn AgentEventSink> = Arc::new(RecordingEvents {
            log: Arc::clone(&log),
            abort_after_result: Some(abort),
        });

        let outcome = scheduler
            .execute_batch(
                &RunId::new("run"),
                &assistant(),
                context(),
                vec![
                    ToolCall::new("call-1", "one", raw_json("{}")),
                    ToolCall::new("call-2", "two", raw_json("{}")),
                ],
                ToolExecutionMode::Sequential,
                signal,
                events,
                1,
            )
            .await
            .unwrap();

        assert_eq!(outcome.messages.len(), 1);
        assert!(
            log.lock()
                .unwrap()
                .iter()
                .all(|entry| !entry.ends_with("call-2"))
        );
    }

    #[tokio::test]
    async fn added_tool_names_and_agent_context_flow_through_result_hooks() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let observed_contexts = Arc::new(Mutex::new(Vec::new()));
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(RecordingTool {
            name: "one",
            log: Arc::clone(&log),
            added_tool_names: Some(vec!["from-tool".to_string()]),
        })];
        let plugins: Vec<Arc<dyn Plugin>> = vec![Arc::new(RecordingPlugin {
            tools,
            log: Arc::clone(&log),
            patched_added_tool_names: Some(vec![
                "dynamic-one".to_string(),
                "dynamic-two".to_string(),
            ]),
            observed_contexts: Some(Arc::clone(&observed_contexts)),
        })];
        let (plugins, registries) = RegistriesBuilder::new().register_plugins(plugins).unwrap();
        let scheduler = ToolScheduler::new(
            Arc::new(registries),
            Arc::new(plugins),
            PathBuf::from("."),
            8,
        );
        let (_abort, signal) = AbortHandle::new();
        let events: Arc<dyn AgentEventSink> = Arc::new(RecordingEvents {
            log,
            abort_after_result: None,
        });

        let agent_context = context();
        let outcome = scheduler
            .execute_batch(
                &RunId::new("run"),
                &assistant(),
                Arc::clone(&agent_context),
                vec![ToolCall::new("call-1", "one", raw_json("{}"))],
                ToolExecutionMode::Sequential,
                signal,
                events,
                1,
            )
            .await
            .unwrap();

        assert_eq!(
            outcome.messages[0].added_tool_names.as_deref(),
            Some(["dynamic-one".to_string(), "dynamic-two".to_string()].as_slice())
        );
        let observed_contexts = observed_contexts.lock().unwrap();
        assert_eq!(observed_contexts.len(), 2);
        assert!(Arc::ptr_eq(&observed_contexts[0], &agent_context));
        assert!(Arc::ptr_eq(&observed_contexts[1], &agent_context));
        assert_eq!(observed_contexts[0].system_prompt, "test system prompt");
        assert!(observed_contexts[0].messages.last().unwrap().is_assistant());
        assert_eq!(observed_contexts[0].active_tools, ["one", "two"]);
    }

    #[tokio::test]
    async fn parallel_calls_end_in_completion_order_and_emit_results_in_source_order() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(DelayedTool {
                name: "one",
                delay: Duration::from_millis(30),
                log: Arc::clone(&log),
            }),
            Arc::new(DelayedTool {
                name: "two",
                delay: Duration::from_millis(1),
                log: Arc::clone(&log),
            }),
        ];
        let plugins: Vec<Arc<dyn Plugin>> = vec![Arc::new(RecordingPlugin {
            tools,
            log: Arc::clone(&log),
            patched_added_tool_names: None,
            observed_contexts: None,
        })];
        let (plugins, registries) = RegistriesBuilder::new().register_plugins(plugins).unwrap();
        let scheduler = ToolScheduler::new(
            Arc::new(registries),
            Arc::new(plugins),
            PathBuf::from("."),
            8,
        );
        let (_abort, signal) = AbortHandle::new();
        let events: Arc<dyn AgentEventSink> = Arc::new(RecordingEvents {
            log: Arc::clone(&log),
            abort_after_result: None,
        });

        let outcome = scheduler
            .execute_batch(
                &RunId::new("run"),
                &assistant(),
                context(),
                vec![
                    ToolCall::new("call-1", "one", raw_json("{}")),
                    ToolCall::new("call-2", "two", raw_json("{}")),
                ],
                ToolExecutionMode::Parallel,
                signal,
                events,
                1,
            )
            .await
            .unwrap();

        assert_eq!(outcome.messages[0].tool_call_id.as_str(), "call-1");
        assert_eq!(outcome.messages[1].tool_call_id.as_str(), "call-2");
        assert_eq!(
            *log.lock().unwrap(),
            [
                "start:call-1",
                "prepare:call-1",
                "start:call-2",
                "prepare:call-2",
                "execute:call-2",
                "finalize:call-2",
                "end:call-2",
                "execute:call-1",
                "finalize:call-1",
                "end:call-1",
                "message_start:call-1",
                "message_end:call-1",
                "message_start:call-2",
                "message_end:call-2",
            ]
        );
    }

    /// Records whether each `tool_result` hook saw an interrupted call.
    struct InterruptProbe {
        tool: Arc<dyn Tool>,
        seen: Arc<Mutex<Vec<(String, bool)>>>,
    }

    #[pi_plugin::plugin]
    impl Plugin for InterruptProbe {
        fn id(&self) -> PluginId {
            PluginId::new("interrupt-probe")
        }

        fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
            context.register_tool(Arc::clone(&self.tool))
        }

        async fn tool_result(
            &self,
            _context: AgentPluginContext,
            event: ToolResultEvent,
        ) -> Result<ToolResultPatch, PluginError> {
            self.seen
                .lock()
                .unwrap()
                .push((event.tool_call.id.to_string(), event.interrupted));
            Ok(ToolResultPatch::default())
        }
    }

    fn probe_scheduler(
        tool: Arc<dyn Tool>,
        seen: &Arc<Mutex<Vec<(String, bool)>>>,
    ) -> ToolScheduler {
        let plugins: Vec<Arc<dyn Plugin>> = vec![Arc::new(InterruptProbe {
            tool,
            seen: Arc::clone(seen),
        })];
        let (plugins, registries) = RegistriesBuilder::new().register_plugins(plugins).unwrap();
        ToolScheduler::new(
            Arc::new(registries),
            Arc::new(plugins),
            PathBuf::from("."),
            8,
        )
    }

    #[tokio::test]
    async fn result_hooks_see_a_typed_interruption_marker() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let scheduler = probe_scheduler(
            Arc::new(DelayedTool {
                name: "slow",
                delay: Duration::from_secs(30),
                log: Arc::new(Mutex::new(Vec::new())),
            }),
            &seen,
        );
        let (abort, signal) = AbortHandle::new();
        let events: Arc<dyn AgentEventSink> = Arc::new(RecordingEvents {
            log: Arc::new(Mutex::new(Vec::new())),
            abort_after_result: None,
        });
        let run_id = RunId::new("run");
        let assistant = assistant();
        let batch = scheduler.execute_batch(
            &run_id,
            &assistant,
            context(),
            vec![ToolCall::new("call-1", "slow", raw_json("{}"))],
            ToolExecutionMode::Sequential,
            signal,
            events,
            1,
        );
        tokio::pin!(batch);
        tokio::select! {
            _ = &mut batch => panic!("the slow tool finished before the abort"),
            () = tokio::time::sleep(Duration::from_millis(20)) => abort.abort(),
        }
        batch.await.unwrap();

        assert_eq!(*seen.lock().unwrap(), [("call-1".to_string(), true)]);
    }

    #[tokio::test]
    async fn a_tool_whose_text_says_operation_aborted_is_not_interrupted() {
        struct AbortTextTool(Option<Arc<RawValue>>);

        #[async_trait]
        impl Tool for AbortTextTool {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    output_schema: None,
                    constrained_sampling: None,
                    name: "abort-text".to_string(),
                    label: "abort-text".to_string(),
                    description: "abort-text".to_string(),
                    parameters: raw_json(r#"{"type":"object"}"#),
                    execution_mode: ToolExecutionMode::Sequential,
                    prompt_snippet: None,
                    prompt_guidelines: Vec::new(),
                }
            }

            async fn execute(
                &self,
                _context: ToolContext,
                _tool_call_id: pi_core::ToolCallId,
                _input: Arc<RawValue>,
                _updates: ToolUpdateSink,
            ) -> Result<ToolResult, ToolError> {
                let mut result = ToolResult::error("Operation aborted");
                result.details = self.0.clone();
                Ok(result)
            }
        }

        for details in [None, Some(raw_json("null")), Some(raw_json("{}"))] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let scheduler = probe_scheduler(Arc::new(AbortTextTool(details.clone())), &seen);
            let (_abort, signal) = AbortHandle::new();
            let events: Arc<dyn AgentEventSink> = Arc::new(RecordingEvents {
                log: Arc::new(Mutex::new(Vec::new())),
                abort_after_result: None,
            });
            let outcome = scheduler
                .execute_batch(
                    &RunId::new("run"),
                    &assistant(),
                    context(),
                    vec![ToolCall::new("call-1", "abort-text", raw_json("{}"))],
                    ToolExecutionMode::Sequential,
                    signal,
                    events,
                    1,
                )
                .await
                .unwrap();

            assert!(
                option_document_wire_eq(&outcome.messages[0].details, &details),
                "tool-returned details stay untouched"
            );
            assert_eq!(*seen.lock().unwrap(), [("call-1".to_string(), false)]);
        }
    }

    #[tokio::test]
    async fn panicking_tools_convert_to_error_results_without_dropping_tool_pairing() {
        struct PanickingTool {
            name: &'static str,
            stage: &'static str,
        }

        #[async_trait]
        impl Tool for PanickingTool {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    output_schema: None,
                    constrained_sampling: None,
                    name: self.name.to_string(),
                    label: self.name.to_string(),
                    description: self.name.to_string(),
                    parameters: raw_json(r#"{"type":"object"}"#),
                    execution_mode: ToolExecutionMode::Parallel,
                    prompt_snippet: None,
                    prompt_guidelines: Vec::new(),
                }
            }

            async fn prepare_arguments(
                &self,
                _context: &ToolContext,
                input: Arc<RawValue>,
            ) -> Result<Arc<RawValue>, ToolError> {
                if self.stage == "prepare" {
                    tokio::task::yield_now().await;
                    panic!("prepare panic");
                }
                Ok(input)
            }

            fn validate_arguments(&self, _input: &Arc<RawValue>) -> Result<(), ToolError> {
                if self.stage == "validate" {
                    panic!("validate panic");
                }
                Ok(())
            }

            async fn execute(
                &self,
                _context: ToolContext,
                _tool_call_id: pi_core::ToolCallId,
                _input: Arc<RawValue>,
                _updates: ToolUpdateSink,
            ) -> Result<ToolResult, ToolError> {
                if self.stage == "execute" {
                    tokio::task::yield_now().await;
                    panic!("execute panic");
                }
                Ok(ToolResult::text("healthy ok"))
            }
        }

        let mut builder = pi_plugin::RegistriesBuilder::default();
        let owner = pi_core::PluginId::new("test");
        for (name, stage) in [
            ("panic-prepare", "prepare"),
            ("panic-validate", "validate"),
            ("panic-execute", "execute"),
            ("healthy", "ok"),
        ] {
            builder
                .register_tool(owner.clone(), Arc::new(PanickingTool { name, stage }))
                .unwrap();
        }
        let registries = Arc::new(builder.freeze());
        let plugins = Arc::new(PluginDriver::new(Vec::new()).unwrap());
        let scheduler = ToolScheduler::new(registries, plugins, PathBuf::from("/tmp"), 4);
        let mut ctx = (*context()).clone();
        ctx.active_tools = vec![
            "panic-prepare".to_string(),
            "panic-validate".to_string(),
            "panic-execute".to_string(),
            "healthy".to_string(),
        ];
        let (_abort, signal) = AbortHandle::new();
        let events: Arc<dyn AgentEventSink> = Arc::new(RecordingEvents {
            log: Arc::new(Mutex::new(Vec::new())),
            abort_after_result: None,
        });
        let outcome = scheduler
            .execute_batch(
                &RunId::new("run-panic"),
                &assistant(),
                Arc::new(ctx),
                vec![
                    ToolCall::new("c1", "panic-prepare", raw_json("{}")),
                    ToolCall::new("c2", "panic-validate", raw_json("{}")),
                    ToolCall::new("c3", "panic-execute", raw_json("{}")),
                    ToolCall::new("c4", "healthy", raw_json("{}")),
                ],
                ToolExecutionMode::Parallel,
                signal,
                events,
                1,
            )
            .await
            .unwrap();

        assert_eq!(outcome.messages.len(), 4);
        assert!(outcome.messages[0].is_error);
        assert!(format!("{:?}", outcome.messages[0].content).contains("prepare panic"));
        assert!(outcome.messages[1].is_error);
        assert!(format!("{:?}", outcome.messages[1].content).contains("validate panic"));
        assert!(outcome.messages[2].is_error);
        assert!(format!("{:?}", outcome.messages[2].content).contains("execute panic"));
        assert!(!outcome.messages[3].is_error);
        assert_eq!(
            outcome
                .messages
                .iter()
                .map(|m| m.tool_call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["c1", "c2", "c3", "c4"]
        );
    }
}
