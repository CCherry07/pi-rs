use std::sync::Arc;

use super::super::capabilities::{CommandContextParts, ContextParts, PluginContextEpoch};
use super::super::diagnostics::{PluginDiagnostic, PluginDiagnosticSink, PluginError};
use super::super::session::*;
use super::events::{AGENT_HOOKS, AgentHook};
use super::{
    AgentEndEvent, AgentPluginContext, AgentSettledEvent, AgentStartEvent, BeforeAgentStartEvent,
    BeforeAgentStartPatch, ContextEvent, InputContext, InputEvent, InputPatch, MessageEndEvent,
    MessageStartEvent, MessageUpdateEvent, Plugin, RegisterContext, ToolCallEvent, ToolCallPatch,
    ToolExecutionEndEvent, ToolExecutionStartEvent, ToolExecutionUpdateEvent, ToolResultEvent,
    TurnEndEvent, TurnStartEvent,
};
use crate::{
    AbortSignal, CoreError, Message, PluginId, RegistriesBuilder, Result, RunId, ToolResult,
};

pub(crate) struct RegisteredPlugin {
    pub(crate) id: PluginId,
    pub(crate) plugin: Arc<dyn Plugin>,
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
    pub(crate) plugins: Vec<RegisteredPlugin>,
    routes: AgentHookRoutes,
    context_batches: Vec<Vec<usize>>,
    session_routes: [Vec<usize>; SESSION_HOOKS.len()],
    pub(crate) diagnostics: PluginDiagnosticSink,
    context_epoch: PluginContextEpoch,
}

macro_rules! agent_observers {
    ($($method:ident: $hook:ident => $event:ty),* $(,)?) => {
        $(pub async fn $method(
            &self,
            run_id: &RunId,
            signal: &AbortSignal,
            event: $event,
        ) {
            for registered in self.interested_plugins(AgentHook::$hook) {
                let context = self.agent_plugin_context(registered, run_id, signal);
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
        observer: super::super::diagnostics::PluginDiagnosticObserver,
    ) -> super::super::diagnostics::PluginDiagnosticSubscription {
        self.diagnostics.observe(observer)
    }

    pub fn diagnostics(&self) -> Vec<PluginDiagnostic> {
        self.diagnostics.snapshot()
    }

    pub fn take_diagnostics(&self) -> Vec<PluginDiagnostic> {
        self.diagnostics.take()
    }

    pub(crate) fn session_plugins(
        &self,
        hook: SessionHook,
    ) -> impl Iterator<Item = &RegisteredPlugin> {
        self.session_routes[hook as usize]
            .iter()
            .map(|&index| &self.plugins[index])
    }

    pub(crate) fn interested_plugins(
        &self,
        hook: AgentHook,
    ) -> impl Iterator<Item = &RegisteredPlugin> {
        self.routes
            .get(hook)
            .iter()
            .map(|&index| &self.plugins[index])
    }

    pub(crate) fn agent_plugin_context(
        &self,
        registered: &RegisteredPlugin,
        run_id: &RunId,
        signal: &AbortSignal,
    ) -> AgentPluginContext {
        let context = self.context_parts();
        AgentPluginContext {
            plugin_id: registered.id.clone(),
            run_id: run_id.clone(),
            env: context.env().clone(),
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
        signal: &AbortSignal,
        mut event: InputEvent,
    ) -> std::result::Result<InputPatch, PluginError> {
        let original = event.clone();
        for registered in self.interested_plugins(AgentHook::Input) {
            let context = self.context_parts();
            let context = InputContext {
                plugin_id: registered.id.clone(),
                env: context.env().clone(),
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
        signal: &AbortSignal,
        mut event: BeforeAgentStartEvent,
    ) -> std::result::Result<BeforeAgentStartPatch, PluginError> {
        let mut messages = Vec::new();
        let mut prompt_contributions = Vec::new();
        for registered in self.interested_plugins(AgentHook::BeforeAgentStart) {
            let context = self.agent_plugin_context(registered, run_id, signal);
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
        signal: &AbortSignal,
        mut event: MessageEndEvent,
    ) -> Message {
        for registered in self.interested_plugins(AgentHook::MessageEnd) {
            let context = self.agent_plugin_context(registered, run_id, signal);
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
                            self.agent_plugin_context(&self.plugins[index], run_id, signal)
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
                    let context = self.agent_plugin_context(registered, run_id, signal);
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
        signal: &AbortSignal,
        event: ToolCallEvent,
    ) -> std::result::Result<ToolCallPatch, PluginError> {
        let mut arguments = event.validated_args;
        for registered in self.interested_plugins(AgentHook::ToolCall) {
            let context = self.agent_plugin_context(registered, run_id, signal);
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
            let context = self.agent_plugin_context(registered, run_id, signal);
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

    use crate::{
        AssistantMessage, AssistantStream, InputSource, ModelId, ProviderId, StreamEvent, Usage,
    };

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
        driver
            .agent_start(&RunId::next(), &signal, AgentStartEvent)
            .await;
        let patch = driver
            .input(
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
