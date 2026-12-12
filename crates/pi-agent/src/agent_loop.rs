use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{
    AbortSignal, AgentContext, AgentEvent, AssistantMessage, ContentBlock, Message, ModelId,
    ProviderId, RunId, StopReason, TextContent, ThinkingBudgets, ThinkingLevel, ToolExecutionMode,
    ToolResult, ToolResultMessage, Usage,
};
use pi_plugin::{
    FrozenRegistries, PluginDriver, PreparedToolLoadout, ProviderCallContext, ProviderPluginDriver,
    ProviderRequest,
};
use pi_telemetry::{
    ActiveSpan, AiOperation, AiRequestEnd, AiRequestSpan, AiRequestStart, AiStopReason, SpanStatus,
    TelemetryContext,
};
use pi_utils::time::unix_timestamp_ms as now_ms;

use crate::llm_callbacks::StreamFnError;
use crate::{
    AgentEventSink, AssistantResponse, ConvertToLlm, StreamFn, ToolScheduler, TransformContext,
};

mod response_stream;

#[cfg(test)]
use pi_core::StreamEvent;

#[derive(Debug, thiserror::Error)]
pub enum AgentLoopError {
    #[error("Cannot continue: no messages in context")]
    EmptyContext,
    #[error("Cannot continue from message role: assistant")]
    CannotContinueFromAssistant,
    #[error(
        "No default stream function configured. Pass stream_fn explicitly or configure default_stream_fn."
    )]
    NoDefaultStreamFunction,
    #[error("provider not found: {0}")]
    ProviderNotFound(String),
    #[error("stream assembly failed: {0}")]
    Assembly(String),
    #[error("event dispatch failed: {0}")]
    Event(String),
    #[error("tool scheduling failed: {0}")]
    ToolScheduling(String),
    #[error(transparent)]
    TurnControl(#[from] AgentTurnControlError),
    #[error("maximum tool iterations exceeded: {0}")]
    MaxToolIterations(usize),
}

#[derive(Debug, Clone)]
pub struct AgentLoopConfig {
    pub prompt_state: Option<pi_plugin::RunSystemPrompt>,
    /// Overrides the runtime's configured default for this run.
    pub stream_fn: Option<StreamFn>,
    pub convert_to_llm: ConvertToLlm,
    pub transform_context: Option<TransformContext>,
    pub provider_id: ProviderId,
    pub model_id: ModelId,
    pub thinking_level: ThinkingLevel,
    pub thinking_budgets: Option<ThinkingBudgets>,
    pub block_images: bool,
    pub tool_execution: ToolExecutionMode,
    pub max_tool_iterations: Option<usize>,
    pub max_parallel_tools: usize,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentLoopStop {
    Completed,
    Aborted,
    ProviderError,
    MaxToolIterations,
    TerminatedByTools,
}

#[derive(Debug, Clone)]
pub struct AgentLoopOutcome {
    pub new_messages: Vec<Message>,
    pub final_context: AgentContext,
    pub stop: AgentLoopStop,
}

/// Shared, immutable state captured after one assistant response and its tool
/// batch have completed.
///
/// Cloning this value or any field is O(1). The live loop uses copy-on-write,
/// so retaining a snapshot beyond the callback is safe but may make a later
/// transcript mutation clone the retained data.
#[derive(Debug, Clone)]
pub struct AgentTurnContext {
    pub message: Arc<AssistantMessage>,
    pub tool_results: Arc<Vec<ToolResultMessage>>,
    pub context: Arc<AgentContext>,
    pub new_messages: Arc<Vec<Message>>,
}

/// Run-local replacements applied before the next provider request.
#[derive(Debug, Clone, Default)]
pub struct AgentLoopTurnUpdate {
    pub context: Option<AgentContext>,
    pub provider_id: Option<ProviderId>,
    pub model_id: Option<ModelId>,
    pub thinking_level: Option<ThinkingLevel>,
}

#[derive(Debug, thiserror::Error)]
#[error("turn control failed: {0}")]
pub struct AgentTurnControlError(pub String);

/// Run-local control seam for stopping after a turn and preparing a continuation.
#[async_trait]
pub trait AgentTurnControl: Send + Sync {
    /// A session owner may dispatch enriched turn-end hooks after message persistence.
    /// Return true when the hooks were dispatched; standalone agents use the default driver.
    async fn dispatch_turn_end(
        &self,
        _run_id: RunId,
        _event: pi_plugin::TurnEndEvent,
        _signal: AbortSignal,
    ) -> Result<bool, AgentTurnControlError> {
        Ok(false)
    }

    /// Explicit continuation is checked before queue polling; an existing stop policy wins.
    async fn should_continue_after_turn(
        &self,
        _context: AgentTurnContext,
        _signal: AbortSignal,
    ) -> Result<bool, AgentTurnControlError> {
        Ok(false)
    }

    /// Prepare an actual continuation from the previous completed turn, after
    /// the stop decision and queue polling, but before the next `turn_start`.
    async fn prepare_next_turn(
        &self,
        _context: AgentTurnContext,
        _signal: AbortSignal,
    ) -> Result<Option<AgentLoopTurnUpdate>, AgentTurnControlError> {
        Ok(None)
    }

    /// Decide whether to stop after `turn_end`, before polling either queue.
    /// This also runs for a final response that has no continuation.
    async fn should_stop_after_turn(
        &self,
        _context: AgentTurnContext,
        _signal: AbortSignal,
    ) -> Result<bool, AgentTurnControlError> {
        Ok(false)
    }
}

pub struct NoopAgentTurnControl;

#[async_trait]
impl AgentTurnControl for NoopAgentTurnControl {}

type TurnControlFuture<T> =
    Pin<Box<dyn Future<Output = Result<T, AgentTurnControlError>> + Send + 'static>>;
type PrepareNextTurnFn = dyn Fn(AgentTurnContext, AbortSignal) -> TurnControlFuture<Option<AgentLoopTurnUpdate>>
    + Send
    + Sync;
type ShouldStopAfterTurnFn =
    dyn Fn(AgentTurnContext, AbortSignal) -> TurnControlFuture<bool> + Send + Sync;

/// Closure adapter for [`AgentTurnControl`].
///
/// Hooks that are not configured retain the trait's no-op behavior. The
/// adapter owns future boxing so callers can provide ordinary async closures.
#[derive(Default)]
pub struct FnTurnControl {
    prepare_next_turn: Option<Box<PrepareNextTurnFn>>,
    should_stop_after_turn: Option<Box<ShouldStopAfterTurnFn>>,
}

impl FnTurnControl {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            prepare_next_turn: None,
            should_stop_after_turn: None,
        }
    }

    #[must_use]
    pub fn with_prepare_next_turn<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(AgentTurnContext, AbortSignal) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<AgentLoopTurnUpdate>, AgentTurnControlError>>
            + Send
            + 'static,
    {
        self.prepare_next_turn = Some(Box::new(move |context, signal| {
            Box::pin(callback(context, signal))
        }));
        self
    }

    #[must_use]
    pub fn with_should_stop_after_turn<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(AgentTurnContext, AbortSignal) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<bool, AgentTurnControlError>> + Send + 'static,
    {
        self.should_stop_after_turn = Some(Box::new(move |context, signal| {
            Box::pin(callback(context, signal))
        }));
        self
    }
}

#[async_trait]
impl AgentTurnControl for FnTurnControl {
    async fn prepare_next_turn(
        &self,
        context: AgentTurnContext,
        signal: AbortSignal,
    ) -> Result<Option<AgentLoopTurnUpdate>, AgentTurnControlError> {
        let Some(callback) = &self.prepare_next_turn else {
            return Ok(None);
        };
        callback(context, signal).await
    }

    async fn should_stop_after_turn(
        &self,
        context: AgentTurnContext,
        signal: AbortSignal,
    ) -> Result<bool, AgentTurnControlError> {
        let Some(callback) = &self.should_stop_after_turn else {
            return Ok(false);
        };
        callback(context, signal).await
    }
}

pub trait AgentMessageQueues: Send + Sync {
    fn drain_steering(&self) -> Vec<Message>;
    fn drain_follow_up(&self) -> Vec<Message>;
}

pub struct NoopMessageQueues;

#[derive(Clone)]
pub struct AgentLoopServices {
    pub default_stream_fn: Option<StreamFn>,
    pub generation: u64,
    pub registries: Arc<FrozenRegistries>,
    pub plugins: Arc<PluginDriver>,
    pub provider_plugins: Arc<ProviderPluginDriver>,
    pub queues: Arc<dyn AgentMessageQueues>,
    pub turn_control: Arc<dyn AgentTurnControl>,
    pub telemetry: TelemetryContext,
    pub events: Arc<dyn AgentEventSink>,
}

struct AssistantResponseServices {
    stream_fn: StreamFn,
    generation: u64,
    registries: Arc<FrozenRegistries>,
    plugins: Arc<PluginDriver>,
    provider_plugins: Arc<ProviderPluginDriver>,
    telemetry: TelemetryContext,
    events: Arc<dyn AgentEventSink>,
}

impl AgentMessageQueues for NoopMessageQueues {
    fn drain_steering(&self) -> Vec<Message> {
        Vec::new()
    }

    fn drain_follow_up(&self) -> Vec<Message> {
        Vec::new()
    }
}

pub async fn run_agent_loop(
    run_id: RunId,
    mut prompts: Vec<Message>,
    mut context: AgentContext,
    config: AgentLoopConfig,
    services: AgentLoopServices,
    signal: AbortSignal,
) -> Result<AgentLoopOutcome, AgentLoopError> {
    let events = Arc::clone(&services.events);
    if let Some(update) = config
        .prompt_state
        .as_ref()
        .and_then(|prompt| prompt.section_update(&context.messages, now_ms()))
    {
        prompts.insert(0, Message::System(update));
    }
    let tools = services
        .registries
        .prepare_tool_loadout(&context.active_tools)
        .map_err(|error| AgentLoopError::ProviderNotFound(error.to_string()))?;
    crate::tool_declarations::declare_tool_changes(
        &context.messages,
        &mut prompts,
        &tools.declarations,
        now_ms(),
    );
    let mut new_messages = Vec::with_capacity(prompts.len());
    emit(&events, AgentEvent::AgentStart, &signal).await?;
    emit(&events, AgentEvent::TurnStart, &signal).await?;
    for prompt in prompts {
        emit(
            &events,
            AgentEvent::MessageStart {
                message: prompt.clone(),
            },
            &signal,
        )
        .await?;
        let prompt = emit_message_end(&events, &signal, prompt).await?;
        context.messages.push(prompt.clone());
        new_messages.push(prompt);
    }
    run_loop(
        run_id,
        context,
        new_messages,
        config,
        services,
        signal,
        Some(tools),
    )
    .await
}

pub async fn run_agent_loop_continue(
    run_id: RunId,
    context: AgentContext,
    config: AgentLoopConfig,
    services: AgentLoopServices,
    signal: AbortSignal,
) -> Result<AgentLoopOutcome, AgentLoopError> {
    let events = Arc::clone(&services.events);
    if context.messages.is_empty() {
        return Err(AgentLoopError::EmptyContext);
    }
    if context.messages.last().is_some_and(Message::is_assistant) {
        return Err(AgentLoopError::CannotContinueFromAssistant);
    }
    emit(&events, AgentEvent::AgentStart, &signal).await?;
    emit(&events, AgentEvent::TurnStart, &signal).await?;
    run_loop(run_id, context, Vec::new(), config, services, signal, None).await
}

async fn run_loop(
    run_id: RunId,
    context: AgentContext,
    new_messages: Vec<Message>,
    mut config: AgentLoopConfig,
    services: AgentLoopServices,
    signal: AbortSignal,
    mut initial_tools: Option<PreparedToolLoadout>,
) -> Result<AgentLoopOutcome, AgentLoopError> {
    let AgentLoopServices {
        default_stream_fn,
        generation,
        registries,
        plugins,
        provider_plugins,
        queues,
        turn_control,
        telemetry,
        events,
    } = services;
    let stream_fn = config
        .stream_fn
        .clone()
        .or(default_stream_fn)
        .ok_or(AgentLoopError::NoDefaultStreamFunction)?;
    let mut context = Arc::new(context);
    let mut new_messages = Arc::new(new_messages);
    let scheduler = ToolScheduler::new(
        Arc::clone(&registries),
        Arc::clone(&plugins),
        config.max_parallel_tools,
    );
    let response_services = AssistantResponseServices {
        stream_fn,
        generation,
        registries: Arc::clone(&registries),
        plugins: Arc::clone(&plugins),
        provider_plugins,
        telemetry,
        events: Arc::clone(&events),
    };
    let mut pending = queues.drain_steering();
    let mut tool_iterations = 0usize;
    let mut stop = AgentLoopStop::Completed;
    let mut last_batch_terminated = false;
    let mut last_completed_turn: Option<AgentTurnContext> = None;

    'run: loop {
        let mut should_continue = true;
        while should_continue || !pending.is_empty() {
            if let Some(previous_turn) = last_completed_turn.take() {
                if let Some(update) = turn_control
                    .prepare_next_turn(previous_turn, signal.clone())
                    .await?
                {
                    if let Some(next_context) = update.context {
                        if next_context.system_prompt != context.system_prompt {
                            // A controller's run-local replacement must survive the
                            // next loadout render, just like an agent-start override.
                            config.prompt_state = config
                                .prompt_state
                                .take()
                                .map(|state| state.with_text(next_context.system_prompt.clone()));
                        }
                        context = Arc::new(next_context);
                    }
                    if let Some(provider_id) = update.provider_id {
                        config.provider_id = provider_id;
                    }
                    if let Some(model_id) = update.model_id {
                        config.model_id = model_id;
                    }
                    if let Some(thinking_level) = update.thinking_level {
                        config.thinking_level = thinking_level;
                    }
                }
                // Preparation can queue new steering. Preserve an already
                // drained batch so one-at-a-time delivery stays one-at-a-time.
                if pending.is_empty() {
                    pending = queues.drain_steering();
                }
                emit(&events, AgentEvent::TurnStart, &signal).await?;
            }

            let tools = match initial_tools.take() {
                Some(tools) => tools,
                None => registries
                    .prepare_tool_loadout(&context.active_tools)
                    .map_err(|error| AgentLoopError::ProviderNotFound(error.to_string()))?,
            };
            if let Some(prompt) = &config.prompt_state {
                let prompt = prompt
                    .with_active_tools(&context.active_tools)
                    .map_err(AgentLoopError::Event)?;
                Arc::make_mut(&mut context).system_prompt = prompt.text().to_string();
                if let Some(update) = prompt.section_update(&context.messages, now_ms()) {
                    pending.insert(0, Message::System(update));
                }
                config.prompt_state = Some(prompt);
            }
            crate::tool_declarations::declare_tool_changes(
                &context.messages,
                &mut pending,
                &tools.declarations,
                now_ms(),
            );
            for message in std::mem::take(&mut pending) {
                emit(
                    &events,
                    AgentEvent::MessageStart {
                        message: message.clone(),
                    },
                    &signal,
                )
                .await?;
                let message = emit_message_end(&events, &signal, message).await?;
                Arc::make_mut(&mut context).messages.push(message.clone());
                Arc::make_mut(&mut new_messages).push(message);
            }

            // Pi enters the turn even when cancellation raced with queue
            // polling: already-drained steering is committed before the
            // aborted assistant closes the turn. Avoid returning early here,
            // otherwise those messages disappear from the observable run.
            if signal.is_aborted() {
                // No provider request has begun. Settle this local response with
                // the current turn's catalog identity and requested thinking level,
                // not the previous assistant's model or an RPC-only decoration.
                let stamp = AssistantResponseStamp::new(config.thinking_level);
                let mut assistant = provider_failure_message(
                    &config,
                    "This operation was aborted".to_string(),
                    StopReason::Aborted,
                );
                if let Some(model) = registries.model(&config.provider_id, &config.model_id) {
                    assistant.api.clone_from(&model.api);
                }
                let assistant =
                    emit_message_pair(&events, &signal, &assistant, Some(&stamp)).await?;
                Arc::make_mut(&mut context)
                    .messages
                    .push(Message::assistant(assistant.clone()));
                Arc::make_mut(&mut new_messages).push(Message::assistant(assistant.clone()));
                emit(
                    &events,
                    AgentEvent::TurnEnd {
                        message: assistant.into(),
                        tool_results: Vec::new(),
                    },
                    &signal,
                )
                .await?;
                stop = AgentLoopStop::Aborted;
                break 'run;
            }

            let assistant = stream_assistant_response(
                &run_id,
                Arc::make_mut(&mut context),
                &config,
                &response_services,
                signal.clone(),
                tools,
            )
            .await?;
            Arc::make_mut(&mut new_messages).push(Message::assistant(assistant.clone()));

            if matches!(
                assistant.stop_reason,
                StopReason::Error | StopReason::Aborted
            ) {
                emit(
                    &events,
                    AgentEvent::TurnEnd {
                        message: assistant.clone().into(),
                        tool_results: Vec::new(),
                    },
                    &signal,
                )
                .await?;
                stop = if assistant.stop_reason == StopReason::Aborted {
                    AgentLoopStop::Aborted
                } else {
                    AgentLoopStop::ProviderError
                };
                break 'run;
            }

            let calls = assistant.tool_calls();
            let mut tool_results = Vec::new();
            should_continue = false;
            if !calls.is_empty() {
                tool_iterations = tool_iterations.saturating_add(1);
                if let Some(limit) = config.max_tool_iterations
                    && tool_iterations > limit
                {
                    let batch = fail_unexecuted_tool_calls(
                        calls,
                        &signal,
                        Arc::clone(&events),
                        now_ms(),
                        move |call| {
                            format!(
                                "Tool call \"{}\" was not executed: the maximum of {limit} tool iterations was reached.",
                                call.name
                            )
                        },
                    )
                    .await?;
                    tool_results = batch.messages;
                    for result in &tool_results {
                        let message = Message::tool_result(result.clone());
                        Arc::make_mut(&mut context).messages.push(message.clone());
                        Arc::make_mut(&mut new_messages).push(message);
                    }
                    emit(
                        &events,
                        AgentEvent::TurnEnd {
                            message: assistant.into(),
                            tool_results,
                        },
                        &signal,
                    )
                    .await?;
                    stop = AgentLoopStop::MaxToolIterations;
                    break 'run;
                }

                let batch = if assistant.stop_reason == StopReason::Length {
                    fail_truncated_tool_calls(calls, &signal, Arc::clone(&events), now_ms()).await?
                } else {
                    scheduler
                        .execute_batch(
                            &run_id,
                            &assistant,
                            Arc::clone(&context),
                            calls,
                            config.tool_execution,
                            signal.clone(),
                            Arc::clone(&events),
                            now_ms(),
                        )
                        .await
                        .map_err(|error| AgentLoopError::ToolScheduling(error.to_string()))?
                };
                should_continue = !batch.terminate;
                last_batch_terminated = batch.terminate;
                tool_results = batch.messages;
                for result in &tool_results {
                    if !result.is_error
                        && let Some(names) = &result.added_tool_names
                    {
                        let additions = registries.tool_additions(names, &context.active_tools);
                        Arc::make_mut(&mut context).active_tools.extend(additions);
                    }
                    let message = Message::tool_result(result.clone());
                    Arc::make_mut(&mut context).messages.push(message.clone());
                    Arc::make_mut(&mut new_messages).push(message);
                }
            }

            emit(
                &events,
                AgentEvent::TurnEnd {
                    message: assistant.clone().into(),
                    tool_results: tool_results.clone(),
                },
                &signal,
            )
            .await?;

            let completed_turn = AgentTurnContext {
                message: Arc::new(assistant),
                tool_results: Arc::new(tool_results),
                context: Arc::clone(&context),
                new_messages: Arc::clone(&new_messages),
            };
            if turn_control
                .should_stop_after_turn(completed_turn.clone(), signal.clone())
                .await?
            {
                break 'run;
            }
            should_continue |= turn_control
                .should_continue_after_turn(completed_turn.clone(), signal.clone())
                .await?;
            last_completed_turn = Some(completed_turn);

            // Steering is polled after every completed turn, including a final
            // text-only turn and a terminating tool batch. This matches Pi's
            // contract: steering may keep an otherwise settled run alive.
            pending = queues.drain_steering();
        }

        if stop != AgentLoopStop::Completed {
            break;
        }
        let follow_up = queues.drain_follow_up();
        if follow_up.is_empty() {
            if last_batch_terminated {
                stop = AgentLoopStop::TerminatedByTools;
            }
            break;
        }
        last_batch_terminated = false;
        pending = follow_up;
    }

    emit(
        &events,
        AgentEvent::AgentEnd {
            messages: new_messages.as_ref().clone(),
        },
        &signal,
    )
    .await?;

    Ok(AgentLoopOutcome {
        new_messages: Arc::unwrap_or_clone(new_messages),
        final_context: Arc::unwrap_or_clone(context),
        stop,
    })
}

struct AssistantResponseStamp {
    started: std::time::Instant,
    started_at: i64,
    thinking_level: ThinkingLevel,
}

impl AssistantResponseStamp {
    fn new(thinking_level: ThinkingLevel) -> Self {
        Self {
            started: std::time::Instant::now(),
            started_at: now_ms(),
            thinking_level,
        }
    }
    fn finish(&self, mut message: AssistantMessage) -> AssistantMessage {
        // Forwarded/cached responses and explicitly timed provider responses keep
        // their provenance. Pi only times a response that started in this request.
        if message.duration_ms.is_none() && message.timestamp_ms >= self.started_at {
            message.duration_ms =
                Some((self.started.elapsed().as_secs_f64() * 1000.0).round() as u64);
        }
        message.thinking_level = Some(self.thinking_level);
        message
    }
}

async fn stream_assistant_response(
    run_id: &RunId,
    context: &mut AgentContext,
    config: &AgentLoopConfig,
    services: &AssistantResponseServices,
    signal: AbortSignal,
    loadout: PreparedToolLoadout,
) -> Result<AssistantMessage, AgentLoopError> {
    let generation = services.generation;
    let registries = Arc::clone(&services.registries);
    let plugins = Arc::clone(&services.plugins);
    let provider_plugins = Arc::clone(&services.provider_plugins);
    let events = Arc::clone(&services.events);

    let mut request_messages = plugins
        .context(run_id, &signal, context.messages.clone())
        .await
        .map_err(|error| AgentLoopError::Event(error.to_string()))?;
    if let Some(transform) = &config.transform_context {
        request_messages = transform.call(request_messages, signal.clone()).await;
    }
    crate::tool_declarations::hide_request_declarations(
        &mut request_messages,
        &loadout.hidden_tools,
    );
    if let Some(prompt) = &config.prompt_state
        && prompt.is_forced()
    {
        if prompt.has_sections() {
            let current_tools = pi_core::SystemMessage::current_tools(&request_messages);
            let timestamp_ms = request_messages
                .iter()
                .find_map(|message| match message {
                    Message::System(system) => Some(system.timestamp_ms),
                    _ => None,
                })
                .unwrap_or_else(now_ms);
            let head = pi_core::SystemMessage {
                content: if prompt.text().is_empty() {
                    Vec::new()
                } else {
                    pi_core::SystemMessage::text(prompt.text(), timestamp_ms).content
                },
                sections: Vec::new(),
                tools_added: (!current_tools.is_empty()).then_some(current_tools),
                tools_removed: None,
                timestamp_ms,
            };
            request_messages.retain(|message| !matches!(message, Message::System(_)));
            request_messages.insert(0, Message::System(head));
        } else {
            request_messages.retain_mut(|message| match message {
                Message::System(system) => {
                    system.content.clear();
                    system.sections.clear();
                    system
                        .tools_added
                        .as_ref()
                        .is_some_and(|tools| !tools.is_empty())
                        || system
                            .tools_removed
                            .as_ref()
                            .is_some_and(|tools| !tools.is_empty())
                }
                _ => true,
            });
        }
    }
    let request_messages: Vec<Message> = config
        .convert_to_llm
        .call(request_messages)
        .await
        .into_iter()
        .map(|message| filter_blocked_images(message, config.block_images))
        .collect();
    let system_prompt = match &config.prompt_state {
        Some(prompt) if prompt.has_sections() => "",
        Some(prompt) if prompt.is_forced() => prompt.text(),
        _ => &context.system_prompt,
    };
    let model_spec = registries
        .model(&config.provider_id, &config.model_id)
        .cloned();
    let model_cost = model_spec.as_ref().map(|model| model.cost.clone());
    let api = model_spec
        .as_ref()
        .map_or_else(|| "unknown".to_string(), |model| model.api.clone());
    let request = ProviderRequest {
        model: config.model_id.clone(),
        model_spec,
        system_prompt: system_prompt.to_string(),
        messages: request_messages,
        tools: loadout.tools,
        thinking_level: config.thinking_level,
        thinking_budgets: config.thinking_budgets,
        max_output_tokens: None,
        cache_retention: None,
        headers: Default::default(),
        sampling_params: Default::default(),
        session_id: config.session_id.clone(),
        service_tier: None,
        thinking_display: None,
        metadata_user_id: None,
    };

    events.record_context_request(&request);
    let call_context = ProviderCallContext::new(
        generation,
        config.provider_id.clone(),
        config.model_id.clone(),
        provider_plugins,
    );
    let telemetry_span = services
        .telemetry
        .start_span::<AiRequestSpan>(AiRequestStart {
            operation: AiOperation::Stream,
            provider: config.provider_id.to_string(),
            model: config.model_id.to_string(),
            api: api.clone(),
            streaming: true,
            deferred: None,
        });
    let stamp = AssistantResponseStamp::new(config.thinking_level);
    let request_started = stamp.started;
    let chunk_count = 0_u64;
    let time_to_first_chunk_ms = None;
    let stream_result = tokio::select! {
        biased;
        () = signal.wait() => {
            let mut message = provider_failure_message(config, "Request aborted".to_string(), StopReason::Aborted);
            message.api = api.clone();
            let message = emit_message_pair(&events, &signal, &message, Some(&stamp)).await?;
            context.messages.push(Message::assistant(message.clone()));
            finish_ai_request(&telemetry_span, &message, 0, None);
            return Ok(message);
        }
        result = services.stream_fn.call(request, call_context, signal.child()) => result,
    };
    let stream = match stream_result {
        Ok(AssistantResponse::Stream(stream)) => stream,
        Ok(AssistantResponse::Complete(mut message)) => {
            if let Some(cost) = &model_cost
                && message.usage.cost.total_from_provider != Some(true)
            {
                message.usage.cost = cost.calculate(&message.usage);
            }
            let message = emit_message_pair(&events, &signal, &message, Some(&stamp)).await?;
            context.messages.push(Message::assistant(message.clone()));
            let elapsed_ms =
                u64::try_from(request_started.elapsed().as_millis()).unwrap_or(u64::MAX);
            finish_ai_request(&telemetry_span, &message, 1, Some(elapsed_ms));
            return Ok(message);
        }
        Err(StreamFnError::ProviderNotFound(provider_id)) => {
            return Err(AgentLoopError::ProviderNotFound(provider_id.to_string()));
        }
        Err(StreamFnError::Provider(error)) => {
            let mut message =
                provider_failure_message(config, error.to_string(), StopReason::Error);
            message.api = api.clone();
            let message = emit_message_pair(&events, &signal, &message, Some(&stamp)).await?;
            context.messages.push(Message::assistant(message.clone()));
            finish_ai_request(
                &telemetry_span,
                &message,
                chunk_count,
                time_to_first_chunk_ms,
            );
            return Ok(message);
        }
    };
    let mut response = response_stream::ResponseStream::new(stream, model_cost, request_started);
    let mut started = false;

    loop {
        let item = tokio::select! {
            biased;
            () = signal.wait() => {
                // Deliver parsed deltas in order before closing their blocks.
                // Cancellation stops source polling, not already accepted events.
                while let Some(pending) = response.pop_pending() {
                    let Ok(pending) = pending else { break };
                    if let Some(update) = pending.update {
                        emit(&events, AgentEvent::MessageUpdate { stream: response.assembler.stream(), update }, &signal).await?;
                    }
                }
                for update in response.assembler.close_interrupted_content().map_err(|error| AgentLoopError::Assembly(error.to_string()))? {
                    emit(&events, AgentEvent::MessageUpdate { stream: response.assembler.stream(), update }, &signal).await?;
                }
                let message = response.assembler.failure_message(StopReason::Aborted, "Request was aborted");
                if !started {
                    emit(&events, AgentEvent::MessageStart { message: Message::assistant(message.clone()) }, &signal).await?;
                }
                let message = message_as_assistant(
                    emit_message_end(&events, &signal, Message::assistant(stamp.finish(message))).await?
                )?;
                if started {
                    replace_last_assistant(context, message.clone());
                } else {
                    context.messages.push(Message::assistant(message.clone()));
                }
                finish_ai_request(
                    &telemetry_span,
                    &message,
                    response.chunk_count,
                    response.time_to_first_chunk_ms,
                );
                return Ok(message);
            }
            item = response.next() => item,
        };
        let Some(item) = item else {
            break;
        };
        let update = match item {
            Ok(update) => update,
            Err(error) => {
                let message = response.assembler.failure_message(StopReason::Error, error);
                let message =
                    commit_failed_assistant(context, &events, &signal, message, started, &stamp)
                        .await?;
                finish_ai_request(
                    &telemetry_span,
                    &message,
                    response.chunk_count,
                    response.time_to_first_chunk_ms,
                );
                return Ok(message);
            }
        };
        if update.started && !started {
            let partial = Arc::new(
                response
                    .assembler
                    .snapshot()
                    .map_err(|error| AgentLoopError::Assembly(error.to_string()))?,
            );
            context
                .messages
                .push(Message::Assistant(Arc::clone(&partial)));
            response
                .emit(
                    &events,
                    AgentEvent::MessageStart {
                        message: Message::Assistant(partial),
                    },
                    &signal,
                )
                .await?;
            started = true;
        } else if let Some(stream_update) = update.update {
            response
                .emit(
                    &events,
                    AgentEvent::MessageUpdate {
                        stream: response.assembler.stream(),
                        update: stream_update,
                    },
                    &signal,
                )
                .await?;
        }
    }

    let final_message = match response.assembler.finish() {
        Ok(message) => message,
        Err(error) => {
            let message = response
                .assembler
                .failure_message(StopReason::Error, error.to_string());
            let message =
                commit_failed_assistant(context, &events, &signal, message, started, &stamp)
                    .await?;
            finish_ai_request(
                &telemetry_span,
                &message,
                response.chunk_count,
                response.time_to_first_chunk_ms,
            );
            return Ok(message);
        }
    };
    if started {
        replace_last_assistant(context, final_message.clone());
    } else {
        context
            .messages
            .push(Message::assistant(final_message.clone()));
        emit(
            &events,
            AgentEvent::MessageStart {
                message: Message::assistant(final_message.clone()),
            },
            &signal,
        )
        .await?;
    }
    let final_message = message_as_assistant(
        emit_message_end(
            &events,
            &signal,
            Message::assistant(stamp.finish(final_message)),
        )
        .await?,
    )?;
    replace_last_assistant(context, final_message.clone());
    finish_ai_request(
        &telemetry_span,
        &final_message,
        response.chunk_count,
        response.time_to_first_chunk_ms,
    );
    Ok(final_message)
}

fn filter_blocked_images(mut message: Message, block_images: bool) -> Message {
    if !block_images {
        return message;
    }
    let content = match &mut message {
        Message::User(message) => &mut message.content,
        Message::ToolResult(message) => &mut Arc::make_mut(message).content,
        Message::System(_) | Message::Assistant(_) | Message::Custom(_) => return message,
    };
    if !content
        .iter()
        .any(|block| matches!(block, ContentBlock::Image(_)))
    {
        return message;
    }
    let mut previous_was_placeholder = false;
    *content = std::mem::take(content)
        .into_iter()
        .filter_map(|block| {
            let block = if matches!(block, ContentBlock::Image(_)) {
                ContentBlock::Text(TextContent::new("Image reading is disabled."))
            } else {
                block
            };
            let is_placeholder = matches!(
                &block,
                ContentBlock::Text(text) if text.text == "Image reading is disabled."
            );
            if is_placeholder && previous_was_placeholder {
                return None;
            }
            previous_was_placeholder = is_placeholder;
            Some(block)
        })
        .collect();
    message
}

fn finish_ai_request(
    span: &ActiveSpan<AiRequestSpan>,
    message: &AssistantMessage,
    chunk_count: u64,
    time_to_first_chunk_ms: Option<u64>,
) {
    let stop_reason = match message.stop_reason {
        StopReason::Stop => Some(AiStopReason::Stop),
        StopReason::Length => Some(AiStopReason::Length),
        StopReason::ToolUse => Some(AiStopReason::ToolUse),
        StopReason::Error => Some(AiStopReason::Error),
        StopReason::Aborted => Some(AiStopReason::Aborted),
        StopReason::Deferred => Some(AiStopReason::Deferred),
        StopReason::Pending => None,
    };
    span.set_end_attributes(AiRequestEnd {
        response_model: message.response_model.clone(),
        response_id: message.response_id.clone(),
        stop_reason,
        input_tokens: Some(message.usage.input),
        output_tokens: Some(message.usage.output),
        cache_read_tokens: Some(message.usage.cache_read),
        cache_write_tokens: Some(message.usage.cache_write),
        reasoning_tokens: message.usage.reasoning,
        total_tokens: Some(message.usage.total_tokens),
        cost: Some(message.usage.cost.total),
        chunk_count: Some(chunk_count),
        time_to_first_chunk_ms,
        error_type: message
            .error_message
            .as_ref()
            .map(|_| "provider".to_string()),
        ..AiRequestEnd::default()
    });
    if message.stop_reason == StopReason::Error {
        span.set_status(SpanStatus::Error);
    }
    span.finish();
}

async fn commit_failed_assistant(
    context: &mut AgentContext,
    events: &Arc<dyn AgentEventSink>,
    signal: &AbortSignal,
    message: AssistantMessage,
    started: bool,
    stamp: &AssistantResponseStamp,
) -> Result<AssistantMessage, AgentLoopError> {
    if !started {
        emit(
            events,
            AgentEvent::MessageStart {
                message: Message::assistant(message.clone()),
            },
            signal,
        )
        .await?;
    }
    let message = message_as_assistant(
        emit_message_end(events, signal, Message::assistant(stamp.finish(message))).await?,
    )?;
    if started {
        replace_last_assistant(context, message.clone());
    } else {
        context.messages.push(Message::assistant(message.clone()));
    }
    Ok(message)
}

fn replace_last_assistant(context: &mut AgentContext, message: AssistantMessage) {
    replace_last_assistant_shared(context, Arc::new(message));
}

fn replace_last_assistant_shared(context: &mut AgentContext, message: Arc<AssistantMessage>) {
    if let Some(last) = context.messages.last_mut()
        && last.is_assistant()
    {
        *last = Message::Assistant(message);
    }
}

fn provider_failure_message(
    config: &AgentLoopConfig,
    error: String,
    reason: StopReason,
) -> AssistantMessage {
    AssistantMessage {
        duration_ms: None,
        thinking_level: None,
        content: Vec::new(),
        api: "unknown".to_string(),
        provider: config.provider_id.clone(),
        model: config.model_id.clone(),
        provider_thinking_level: None,
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: Usage::default(),
        stop_reason: reason,
        error_message: Some(error),
        deferred: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp_ms: now_ms(),
    }
}

/// Best-effort outer lifecycle recovery matching Pi's `handleRunFailure`.
///
/// The originating loop error remains the caller's result. Recovery emission
/// deliberately continues after listener failures so the state reducer still
/// observes `message_end`, `turn_end`, and `agent_end` whenever possible.
pub(crate) async fn emit_run_failure_lifecycle(
    events: &Arc<dyn AgentEventSink>,
    signal: &AbortSignal,
    config: &AgentLoopConfig,
    error: &AgentLoopError,
) {
    let reason = if signal.is_aborted() {
        StopReason::Aborted
    } else {
        StopReason::Error
    };
    let mut assistant = provider_failure_message(config, error.to_string(), reason);
    let _ = events
        .emit(
            AgentEvent::MessageStart {
                message: Message::assistant(assistant.clone()),
            },
            signal.clone(),
        )
        .await;
    if let Ok(AgentEvent::MessageEnd {
        message: Message::Assistant(message),
    }) = events
        .emit(
            AgentEvent::MessageEnd {
                message: Message::assistant(assistant.clone()),
            },
            signal.clone(),
        )
        .await
    {
        assistant = Arc::unwrap_or_clone(message);
    }
    let _ = events
        .emit(
            AgentEvent::TurnEnd {
                message: assistant.clone().into(),
                tool_results: Vec::new(),
            },
            signal.clone(),
        )
        .await;
    let _ = events
        .emit(
            AgentEvent::AgentEnd {
                messages: vec![Message::assistant(assistant)],
            },
            signal.clone(),
        )
        .await;
}

async fn emit_message_pair(
    events: &Arc<dyn AgentEventSink>,
    signal: &AbortSignal,
    message: &AssistantMessage,
    stamp: Option<&AssistantResponseStamp>,
) -> Result<AssistantMessage, AgentLoopError> {
    let message = stamp.map_or_else(|| message.clone(), |stamp| stamp.finish(message.clone()));
    emit(
        events,
        AgentEvent::MessageStart {
            message: Message::assistant(message.clone()),
        },
        signal,
    )
    .await?;
    message_as_assistant(emit_message_end(events, signal, Message::assistant(message)).await?)
}

async fn fail_truncated_tool_calls(
    calls: Vec<pi_core::ToolCall>,
    signal: &AbortSignal,
    events: Arc<dyn AgentEventSink>,
    timestamp_ms: i64,
) -> Result<crate::ExecutedToolBatch, AgentLoopError> {
    fail_unexecuted_tool_calls(calls, signal, events, timestamp_ms, |call| {
        format!(
            "Tool call \"{}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.",
            call.name
        )
    })
    .await
}

async fn fail_unexecuted_tool_calls<F>(
    calls: Vec<pi_core::ToolCall>,
    signal: &AbortSignal,
    events: Arc<dyn AgentEventSink>,
    timestamp_ms: i64,
    error_message: F,
) -> Result<crate::ExecutedToolBatch, AgentLoopError>
where
    F: Fn(&pi_core::ToolCall) -> String,
{
    let mut messages = Vec::with_capacity(calls.len());
    for call in calls {
        emit(
            &events,
            AgentEvent::ToolExecutionStart {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                args: call.arguments.clone(),
            },
            signal,
        )
        .await?;
        let result = ToolResult::error(error_message(&call));
        emit(
            &events,
            AgentEvent::ToolExecutionEnd {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                result: result.clone(),
                is_error: true,
                duration_ms: None,
            },
            signal,
        )
        .await?;
        let message = ToolResultMessage {
            duration_ms: None,
            tool_call_id: call.id,
            tool_name: call.name,
            content: result.content,
            details: result.details,
            usage: result.usage,
            added_tool_names: None,
            is_error: true,
            timestamp_ms,
        };
        emit(
            &events,
            AgentEvent::MessageStart {
                message: Message::tool_result(message.clone()),
            },
            signal,
        )
        .await?;
        let message = message_as_tool_result(
            emit_message_end(&events, signal, Message::tool_result(message)).await?,
        )?;
        messages.push(message);
    }
    Ok(crate::ExecutedToolBatch {
        messages,
        terminate: false,
    })
}

async fn emit(
    events: &Arc<dyn AgentEventSink>,
    event: AgentEvent,
    signal: &AbortSignal,
) -> Result<(), AgentLoopError> {
    events
        .emit(event, signal.clone())
        .await
        .map(|_| ())
        .map_err(|error| AgentLoopError::Event(error.to_string()))
}

async fn emit_message_end(
    events: &Arc<dyn AgentEventSink>,
    signal: &AbortSignal,
    message: Message,
) -> Result<Message, AgentLoopError> {
    match events
        .emit(AgentEvent::MessageEnd { message }, signal.clone())
        .await
        .map_err(|error| AgentLoopError::Event(error.to_string()))?
    {
        AgentEvent::MessageEnd { message } => Ok(message),
        event => Err(AgentLoopError::Event(format!(
            "message_end dispatch returned a different event: {event:?}"
        ))),
    }
}

fn message_as_assistant(message: Message) -> Result<AssistantMessage, AgentLoopError> {
    match message {
        Message::Assistant(message) => Ok(Arc::unwrap_or_clone(message)),
        message => Err(AgentLoopError::Event(format!(
            "message_end changed assistant role to {message:?}"
        ))),
    }
}

fn message_as_tool_result(message: Message) -> Result<ToolResultMessage, AgentLoopError> {
    match message {
        Message::ToolResult(message) => Ok(Arc::unwrap_or_clone(message)),
        message => Err(AgentLoopError::Event(format!(
            "message_end changed tool-result role to {message:?}"
        ))),
    }
}

#[cfg(test)]
#[path = "agent_loop/tests.rs"]
mod conformance_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use pi_core::{ImageContent, ToolCallId, ToolResultMessage};

    #[test]
    fn blocked_images_are_replaced_only_in_the_provider_projection() {
        let original = Message::tool_result(ToolResultMessage {
            duration_ms: None,
            tool_call_id: ToolCallId::new("call"),
            tool_name: "read".to_string(),
            content: vec![
                ContentBlock::Image(ImageContent {
                    data: "one".to_string(),
                    mime_type: "image/png".to_string(),
                }),
                ContentBlock::Image(ImageContent {
                    data: "two".to_string(),
                    mime_type: "image/png".to_string(),
                }),
                ContentBlock::Text(TextContent::new("kept")),
            ],
            details: None,
            usage: None,
            added_tool_names: None,
            is_error: false,
            timestamp_ms: 0,
        });

        let filtered = filter_blocked_images(original.clone(), true);

        let Message::ToolResult(filtered) = filtered else {
            panic!("expected tool result")
        };
        assert_eq!(filtered.content.len(), 2);
        assert!(matches!(
            &filtered.content[0],
            ContentBlock::Text(text) if text.text == "Image reading is disabled."
        ));
        assert!(matches!(
            &filtered.content[1],
            ContentBlock::Text(text) if text.text == "kept"
        ));
        let Message::ToolResult(original) = original else {
            panic!("expected tool result")
        };
        assert!(matches!(original.content[0], ContentBlock::Image(_)));
    }
}
