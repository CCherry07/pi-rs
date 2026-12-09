//! Unified Agent & Session plugin adapter for JavaScript extensions.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_core::session::CompactionEntry;
use pi_core::{
    AbortSignal, AssistantStreamId, ContentBlock, CustomMessage, CustomMessageContent,
    ImageContent, Message, PluginId, RunId, StreamEvent, ToolResult, Usage,
};
use pi_plugin::{
    AgentEndEvent, AgentHook, AgentHookInterests, AgentPluginContext, AgentSettledEvent,
    AgentStartEvent, BeforeAgentStartEvent, BeforeAgentStartPatch, Command, ContextEvent,
    ContextHookBatch, ContextPatch, InputContext, InputEvent, InputPatch, InputSource,
    InputStreamingBehavior, MessageEndEvent, MessageEndPatch, MessageStartEvent,
    MessageUpdateEvent, Plugin, PluginContextHandle, PluginContextScope, PluginError,
    RegisterContext, SessionBeforeCompactEvent, SessionBeforeCompactResult, SessionBeforeForkEvent,
    SessionBeforeForkResult, SessionBeforeSwitchEvent, SessionBeforeSwitchResult,
    SessionBeforeTreeEvent, SessionBeforeTreeResult, SessionCompactEvent,
    SessionCompactFailedEvent, SessionForkPosition, SessionInfoChangedEvent, SessionPluginContext,
    SessionShutdownEvent, SessionShutdownReason, SessionStartEvent, SessionStartReason,
    SessionSwitchReason, SessionTreeEvent, SessionTreeSummary, ToolCallEvent, ToolCallPatch,
    ToolExecutionEndEvent, ToolExecutionStartEvent, ToolExecutionUpdateEvent, ToolResultEvent,
    ToolResultPatch, TurnEndEvent, TurnStartEvent,
};
use pi_utils::time::unix_timestamp_ms as now_ms;
use serde::Deserialize;
use serde_json::{Value, json};

use super::tool::{JsTool, JsToolResultPatch};
use super::{
    BoundaryBeforeSettleEventRef, BoundaryTurnEventRef, JsCompactionPreparationRef,
    JsFileOperationsRef, JsSessionBeforeCompactEventRef, JsSessionBeforeTreeEventRef,
    JsTreePreparationRef, hook_invocation_payload,
};
use crate::generation::{JsGenerationLease, JsInvokeError};
use crate::manifest::{
    AGENT_HOOKS, JsHookBatchCallback, JsInvocation, JsInvocationKind, SESSION_HOOKS,
};
use crate::{NEXT_JS_INVOCATION_ID, deserialize_json, raw_from_value, serialize_json_value};

pub(crate) struct JsPlugin {
    pub(crate) id: PluginId,
    pub(crate) tools: Vec<Arc<JsTool>>,
    pub(crate) commands: Vec<Arc<dyn Command>>,
    pub(crate) hooks: Vec<JsAgentHook>,
    pub(crate) dynamic_hooks: bool,
    pub(crate) context_batch: Arc<JsContextHooks>,
    pub(crate) session_hooks: Vec<JsAgentHook>,
    pub(crate) lease: Arc<JsGenerationLease>,
    pub(crate) active_streams: Mutex<HashMap<RunId, ActiveJsStream>>,
    pub(crate) boundary_snapshots: Mutex<HashMap<u64, Vec<JsAgentHook>>>,
}

pub(crate) struct ActiveJsStream {
    id: AssistantStreamId,
}

#[derive(Clone)]
pub(crate) struct JsAgentHook {
    pub(crate) source_path: Option<String>,
    pub(crate) plugin_id: PluginId,
    pub(crate) name: String,
    pub(crate) callback_id: String,
}

impl JsAgentHook {
    pub(super) fn failure(&self, hook: &'static str, message: impl Into<String>) -> PluginError {
        PluginError::Hook {
            plugin_id: self.plugin_id.clone(),
            hook,
            source_path: self.source_path.clone(),
            message: message.into(),
        }
    }
}

pub(crate) struct JsContextHooks {
    pub(crate) lease: Arc<JsGenerationLease>,
    pub(crate) dynamic_hooks: bool,
    pub(crate) hooks: HashMap<PluginId, Vec<JsAgentHook>>,
}

#[async_trait]
impl ContextHookBatch for JsContextHooks {
    async fn context(
        &self,
        contexts: Vec<AgentPluginContext>,
        event: ContextEvent,
    ) -> Result<ContextPatch, PluginError> {
        let mut hooks: Vec<(AgentPluginContext, JsAgentHook)> = Vec::new();
        if self.dynamic_hooks {
            let Some(context) = contexts.first() else {
                return Ok(ContextPatch::default());
            };
            let snapshot = self
                .lease
                .snapshot_hooks("context")
                .await
                .map_err(|error| {
                    PluginError::Failure(format!(
                        "cannot snapshot JavaScript context hooks: {error}"
                    ))
                })?
                .unwrap_or_default();
            hooks.extend(snapshot.into_iter().map(|hook| {
                let plugin_id = PluginId::new(hook.plugin_id);
                (
                    context
                        .for_adapter_plugin(plugin_id.clone())
                        .with_diagnostic_source(hook.source_path.clone()),
                    JsAgentHook {
                        source_path: hook.source_path,
                        plugin_id,
                        name: "context".to_string(),
                        callback_id: hook.callback_id,
                    },
                )
            }));
        } else {
            for context in contexts {
                if let Some(callbacks) = self.hooks.get(context.plugin_id()) {
                    hooks.extend(
                        callbacks
                            .iter()
                            .cloned()
                            .map(|hook| (context.clone(), hook)),
                    );
                }
            }
        }
        let mut messages = event.messages;
        let mut changed = false;
        let mut remaining = hooks.as_slice();
        while let Some((context, _)) = remaining.first() {
            if context.signal().is_aborted() {
                break;
            }
            let callbacks = remaining
                .iter()
                .map(|(context, hook)| JsHookBatchCallback {
                    callback_id: hook.callback_id.clone(),
                    context: agent_plugin_context_value(context),
                })
                .collect();
            let visible_messages: Arc<Vec<Message>> = Arc::new(
                messages
                    .iter()
                    .filter(|message| !matches!(message, Message::System(_)))
                    .cloned()
                    .collect(),
            );
            let response = self
                .lease
                .invoke_context_hook_batch(
                    callbacks,
                    Arc::clone(&visible_messages),
                    context.plugin_context_handle(),
                    context.signal(),
                )
                .await;
            let response = match response {
                Ok(response) if response.processed > 0 && response.processed <= remaining.len() => {
                    response
                }
                response => {
                    let message = match response {
                        Ok(_) => "JavaScript context batch returned an invalid processed count"
                            .to_string(),
                        Err(JsInvokeError::Aborted) => {
                            "JavaScript context hook batch was aborted".to_string()
                        }
                        Err(JsInvokeError::Callback(error)) => error.message,
                    };
                    for (context, hook) in remaining {
                        report_agent_hook_error(context, "context", hook, message.clone());
                    }
                    break;
                }
            };
            for error in response.errors {
                if let Some((context, hook)) = remaining[..response.processed]
                    .iter()
                    .find(|(_, hook)| hook.callback_id == error.callback_id)
                {
                    report_agent_hook_error(context, "context", hook, error.message);
                }
            }
            if let Some(replacement) = response.replacement {
                match serde_json::from_value::<Vec<Message>>(replacement.messages) {
                    Ok(replacement) if replacement != *visible_messages => {
                        messages = Arc::new(restore_system_messages(&messages, replacement));
                        changed = true;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        let (context, hook) = &remaining[response.processed - 1];
                        report_agent_hook_error(
                            context,
                            "context",
                            hook,
                            format!("invalid messages result: {error}"),
                        );
                    }
                }
            }
            remaining = &remaining[response.processed..];
        }
        Ok(ContextPatch {
            messages: changed.then(|| Arc::unwrap_or_clone(messages)),
        })
    }
}

fn restore_system_messages(current: &[Message], mut returned: Vec<Message>) -> Vec<Message> {
    let mut head: Option<pi_core::SystemMessage> = None;
    let mut content = Vec::new();
    for message in current {
        let Message::System(message) = message else {
            continue;
        };
        let head = head.get_or_insert_with(|| pi_core::SystemMessage {
            content: Vec::new(),
            sections: Vec::new(),
            tools_added: None,
            tools_removed: None,
            timestamp_ms: message.timestamp_ms,
        });
        let text = message.instruction_text();
        if !text.is_empty() {
            content.push(text);
        }
        for (name, value) in &message.sections {
            if let Some(index) = head.sections.iter().position(|(key, _)| key == name) {
                if value.is_some() {
                    head.sections[index].1.clone_from(value);
                } else {
                    head.sections.remove(index);
                }
            } else if value.is_some() {
                head.sections.push((name.clone(), value.clone()));
            }
        }
    }
    if let Some(mut head) = head {
        let tools = pi_core::SystemMessage::current_tools(current);
        head.tools_added = (!tools.is_empty()).then_some(tools);
        if !content.is_empty() {
            head.content =
                pi_core::SystemMessage::text(content.join("\n\n"), head.timestamp_ms).content;
        }
        returned.insert(0, Message::System(head));
    }
    returned
}

impl JsPlugin {
    fn hook_callbacks<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a JsAgentHook> {
        self.hooks.iter().filter(move |hook| hook.name == name)
    }

    async fn hook_snapshot(&self, name: &'static str) -> Result<Vec<JsAgentHook>, PluginError> {
        if self.dynamic_hooks {
            match self.lease.snapshot_hooks(name).await {
                Ok(Some(snapshot)) => {
                    return Ok(snapshot
                        .into_iter()
                        .map(|hook| JsAgentHook {
                            source_path: hook.source_path,
                            plugin_id: PluginId::new(hook.plugin_id),
                            name: name.to_string(),
                            callback_id: hook.callback_id,
                        })
                        .collect());
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(PluginError::Failure(format!(
                        "cannot snapshot JavaScript {name} hooks: {error}"
                    )));
                }
            }
        }
        Ok(self.hook_callbacks(name).cloned().collect())
    }

    async fn invoke_hook(
        &self,
        name: &'static str,
        hook: &JsAgentHook,
        native_context: PluginContextHandle,
        context: Value,
        event: Value,
        signal: &AbortSignal,
    ) -> Result<Value, PluginError> {
        self.lease
            .invoke(
                &hook.callback_id,
                JsInvocationKind::AgentHook,
                hook_invocation_payload(name, context, event),
                native_context,
                Some(signal),
            )
            .await
            .map_err(|error| {
                hook.failure(
                    name,
                    match error {
                        JsInvokeError::Aborted => "JavaScript hook was aborted".to_string(),
                        JsInvokeError::Callback(error) => error.message,
                    },
                )
            })
    }

    async fn notify_hooks(
        &self,
        name: &'static str,
        context: &AgentPluginContext,
        event: Value,
    ) -> Result<(), PluginError> {
        let hooks = self.hook_snapshot(name).await?;
        if hooks.is_empty() {
            return Ok(());
        }
        let callbacks = hooks
            .iter()
            .map(|hook| {
                let callback_context = context
                    .for_adapter_plugin(hook.plugin_id.clone())
                    .with_diagnostic_source(hook.source_path.clone());
                JsHookBatchCallback {
                    callback_id: hook.callback_id.clone(),
                    context: agent_plugin_context_value(&callback_context),
                }
            })
            .collect();
        let result = self
            .lease
            .invoke_hook_batch(
                name,
                callbacks,
                event,
                context.plugin_context_handle(),
                context.signal(),
            )
            .await;
        match result {
            Ok(result) => {
                for error in result.errors {
                    let Some(hook) = hooks
                        .iter()
                        .find(|hook| hook.callback_id == error.callback_id)
                    else {
                        continue;
                    };
                    report_agent_hook_error(context, name, hook, error.message);
                }
            }
            Err(error) => {
                let message = match error {
                    JsInvokeError::Aborted => "JavaScript hook batch was aborted".to_string(),
                    JsInvokeError::Callback(error) => error.message,
                };
                for hook in &hooks {
                    report_agent_hook_error(context, name, hook, message.clone());
                }
            }
        }
        Ok(())
    }

    async fn notify_stream_hooks(
        &self,
        context: &AgentPluginContext,
        event: MessageUpdateEvent,
    ) -> Result<(), PluginError> {
        const HOOK: &str = "message_update";
        let hooks = self.hook_snapshot(HOOK).await?;
        if hooks.is_empty() {
            if let Some(active_stream) = self
                .active_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(context.run_id())
            {
                self.lease.release_stream(&active_stream.id);
            }
            return Ok(());
        }
        let stream_id = event.stream.id().clone();
        let initial_message = {
            let mut active = self
                .active_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if active
                .get(context.run_id())
                .is_some_and(|active_stream| active_stream.id == stream_id)
            {
                None
            } else {
                active.insert(
                    context.run_id().clone(),
                    ActiveJsStream {
                        id: stream_id.clone(),
                    },
                );
                event.stream.snapshot()
            }
        };
        let callbacks = hooks
            .iter()
            .map(|hook| {
                let callback_context = context
                    .for_adapter_plugin(hook.plugin_id.clone())
                    .with_diagnostic_source(hook.source_path.clone());
                JsHookBatchCallback {
                    callback_id: hook.callback_id.clone(),
                    context: agent_plugin_context_value(&callback_context),
                }
            })
            .collect::<Vec<_>>()
            .into();
        let is_done = matches!(event.update.as_ref(), StreamEvent::Done { .. });
        let result = self
            .lease
            .invoke_stream_hook_batch(
                callbacks,
                stream_id.clone().to_string(),
                initial_message,
                event.update,
                context.plugin_context_handle(),
                context.signal(),
            )
            .await;
        let reset_stream = result.is_err();
        if is_done || reset_stream {
            let mut active = self
                .active_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if active
                .get(context.run_id())
                .is_some_and(|active_stream| active_stream.id == stream_id)
            {
                active.remove(context.run_id());
            }
        }
        if reset_stream {
            self.lease.release_stream(&stream_id);
        }
        match result {
            Ok(result) => {
                for error in result.errors {
                    let Some(hook) = hooks
                        .iter()
                        .find(|hook| hook.callback_id == error.callback_id)
                    else {
                        continue;
                    };
                    report_agent_hook_error(context, HOOK, hook, error.message);
                }
            }
            Err(error) => {
                let message = match error {
                    JsInvokeError::Aborted => {
                        "JavaScript stream hook batch was aborted".to_string()
                    }
                    JsInvokeError::Callback(error) => error.message,
                };
                for hook in &hooks {
                    report_agent_hook_error(context, HOOK, hook, message.clone());
                }
            }
        }
        Ok(())
    }
}

fn report_agent_hook_error(
    context: &AgentPluginContext,
    name: &'static str,
    hook: &JsAgentHook,
    message: impl Into<String>,
) {
    let callback_context = context
        .for_adapter_plugin(hook.plugin_id.clone())
        .with_diagnostic_source(hook.source_path.clone());
    callback_context.report_hook_failure(name, &hook.failure(name, message));
}

fn agent_plugin_context_value(context: &AgentPluginContext) -> Value {
    json!({
        "pluginId": context.plugin_id().as_str(),
        "runId": context.run_id().as_str(),
        "cwd": crate::projection::env_cwd_string(context.env()),
        "workspace": crate::projection::env_workspace_value(context.env()),
    })
}

fn input_source(source: InputSource) -> &'static str {
    match source {
        InputSource::Interactive => "interactive",
        InputSource::Rpc => "rpc",
        InputSource::Extension => "extension",
    }
}

fn input_streaming_behavior(behavior: InputStreamingBehavior) -> &'static str {
    match behavior {
        InputStreamingBehavior::Steer => "steer",
        InputStreamingBehavior::FollowUp => "followUp",
    }
}

fn input_images_value(images: &[ImageContent]) -> Value {
    Value::Array(
        images
            .iter()
            .map(|image| {
                json!({
                    "type": "image",
                    "data": image.data,
                    "mimeType": image.mime_type,
                })
            })
            .collect(),
    )
}

fn parse_input_images(value: &Value) -> Result<Vec<ImageContent>, String> {
    let blocks = serde_json::from_value::<Vec<ContentBlock>>(value.clone())
        .map_err(|error| format!("invalid input images result: {error}"))?;
    blocks
        .into_iter()
        .map(|block| match block {
            ContentBlock::Image(image) => Ok(image),
            _ => Err("input images result may only contain image blocks".to_string()),
        })
        .collect()
}

fn pi_prompt_input(messages: &[Message]) -> (String, Vec<ContentBlock>) {
    let Some(user) = messages.iter().rev().find_map(|message| match message {
        Message::User(user) => Some(user),
        Message::System(_)
        | Message::Assistant(_)
        | Message::ToolResult(_)
        | Message::Custom(_) => None,
    }) else {
        return (String::new(), Vec::new());
    };

    let mut prompt = String::new();
    let mut images = Vec::new();
    for block in &user.content {
        match block {
            ContentBlock::Text(text) => prompt.push_str(&text.text),
            ContentBlock::Image(_) => images.push(block.clone()),
            ContentBlock::Thinking(_) | ContentBlock::ToolCall(_) => {}
        }
    }
    (prompt, images)
}

fn before_agent_start_message(value: &Value) -> Result<Message, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "message must be an object".to_string())?;
    let custom_type = object
        .get("customType")
        .and_then(Value::as_str)
        .ok_or_else(|| "message.customType must be a string".to_string())?
        .to_string();
    let content = match object.get("content") {
        None | Some(Value::Null) => CustomMessageContent::default(),
        Some(Value::String(text)) => CustomMessageContent::Text(text.clone()),
        Some(Value::Array(_)) => {
            let blocks: Vec<ContentBlock> = serde_json::from_value(
                object
                    .get("content")
                    .expect("matched message content")
                    .clone(),
            )
            .map_err(|error| format!("message.content is invalid: {error}"))?;
            if blocks
                .iter()
                .any(|block| !matches!(block, ContentBlock::Text(_) | ContentBlock::Image(_)))
            {
                return Err("message.content only supports text and image blocks".to_string());
            }
            CustomMessageContent::Blocks(blocks)
        }
        Some(_) => {
            return Err("message.content must be a string, an array, null, or omitted".to_string());
        }
    };
    let display = match object.get("display") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(display)) => *display,
        Some(_) => return Err("message.display must be a boolean".to_string()),
    };
    Ok(Message::custom(CustomMessage {
        custom_type,
        content,
        display,
        details: object.get("details").map(raw_from_value).transpose()?,
        timestamp_ms: now_ms(),
    }))
}

fn message_end_replacement(value: &Value) -> Result<Message, String> {
    let mut value = value.clone();
    let object = value
        .as_object_mut()
        .ok_or_else(|| "message_end replacement must be an object".to_string())?;
    if matches!(
        object.get("role").and_then(Value::as_str),
        Some("user" | "assistant" | "toolResult" | "custom")
    ) && object.get("content").is_none_or(Value::is_null)
    {
        object.insert("content".to_string(), Value::Array(Vec::new()));
    }
    serde_json::from_value(value)
        .map_err(|error| format!("invalid message_end replacement: {error}"))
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

#[async_trait]
impl Plugin for JsPlugin {
    type Options = ();

    fn id(&self) -> PluginId {
        self.id.clone()
    }

    fn session_hook_interests(&self) -> pi_plugin::SessionHookInterests {
        let hooks: Vec<_> = if self.dynamic_hooks {
            SESSION_HOOKS
                .iter()
                .map(|name| {
                    pi_plugin::SessionHook::from_name(name)
                        .expect("validated JavaScript session hook must have a core route")
                })
                .collect()
        } else {
            self.session_hooks
                .iter()
                .map(|hook| {
                    pi_plugin::SessionHook::from_name(&hook.name).expect("validated session hook")
                })
                .collect()
        };
        pi_plugin::SessionHookInterests::from_hooks(&hooks)
    }

    fn hook_interests(&self) -> AgentHookInterests {
        let mut hooks: Vec<_> = if self.dynamic_hooks {
            AGENT_HOOKS
                .iter()
                .map(|name| {
                    AgentHook::from_name(name)
                        .expect("validated JavaScript agent hook must have a core route")
                })
                .collect()
        } else {
            self.hooks
                .iter()
                .map(|hook| {
                    AgentHook::from_name(&hook.name)
                        .expect("validated JavaScript agent hook must have a core route")
                })
                .collect()
        };
        if hooks.contains(&AgentHook::MessageUpdate) && !hooks.contains(&AgentHook::MessageEnd) {
            hooks.push(AgentHook::MessageEnd);
        }
        AgentHookInterests::from_hooks(&hooks)
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        for tool in &self.tools {
            context.register_tool_with_discovery_override(
                tool.clone(),
                pi_plugin::ToolDiscovery {
                    namespace: tool.namespace.clone(),
                    ..Default::default()
                },
            );
        }
        for command in &self.commands {
            context.register_command(Arc::clone(command))?;
        }
        Ok(())
    }

    async fn input(
        &self,
        context: InputContext,
        event: InputEvent,
    ) -> Result<InputPatch, PluginError> {
        let original = event.clone();
        let mut text = event.text;
        let mut images = event.images;
        let hooks = self.hook_snapshot("input").await?;
        for hook in &hooks {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let context_value = json!({
                "pluginId": callback_context.plugin_id().as_str(),
                "cwd": crate::projection::env_cwd_string(callback_context.env()),
                "workspace": crate::projection::env_workspace_value(callback_context.env()),
            });
            let mut event_value = json!({
                "type": "input",
                "text": text,
                "source": input_source(event.source),
            });
            if let Some(current_images) = &images {
                event_value
                    .as_object_mut()
                    .expect("input event is an object")
                    .insert("images".to_string(), input_images_value(current_images));
            }
            if let Some(behavior) = event.streaming_behavior {
                event_value
                    .as_object_mut()
                    .expect("input event is an object")
                    .insert(
                        "streamingBehavior".to_string(),
                        Value::String(input_streaming_behavior(behavior).to_string()),
                    );
            }
            let result = match self
                .invoke_hook(
                    "input",
                    hook,
                    callback_context.plugin_context_handle(),
                    context_value,
                    event_value,
                    callback_context.signal(),
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    callback_context.report_hook_failure("input", &error);
                    continue;
                }
            };
            match result.get("action").and_then(Value::as_str) {
                None | Some("continue") => {}
                Some("handled") => return Ok(InputPatch::Handled),
                Some("transform") => {
                    let Some(next_text) = result.get("text").and_then(Value::as_str) else {
                        callback_context
                            .report_hook_error("input", "transform result is missing text");
                        continue;
                    };
                    let next_images = match result.get("images") {
                        Some(value) if !value.is_null() => match parse_input_images(value) {
                            Ok(images) => Some(images),
                            Err(error) => {
                                callback_context.report_hook_error("input", error);
                                continue;
                            }
                        },
                        _ => images.clone(),
                    };
                    text = next_text.to_string();
                    images = next_images;
                }
                Some(action) => {
                    callback_context
                        .report_hook_error("input", format!("invalid input action: {action}"));
                }
            }
        }
        Ok(if text == original.text && images == original.images {
            InputPatch::Continue
        } else {
            InputPatch::Transform { text, images }
        })
    }

    async fn before_agent_start(
        &self,
        context: AgentPluginContext,
        event: BeforeAgentStartEvent,
    ) -> Result<BeforeAgentStartPatch, PluginError> {
        let original_system_prompt = event.system_prompt;
        let mut system_prompt = original_system_prompt.clone();
        let mut prompt_state = event.prompt_state;
        let mut messages = Vec::new();
        let (prompt, images) = pi_prompt_input(&event.input_messages);
        let plugin_context = context.plugin_context_handle();
        let mut system_prompt_options = prompt_state
            .as_ref()
            .map(|state| state.options().clone())
            .unwrap_or_else(|| {
                plugin_context
                    .access_for_adapter()
                    .and_then(|access| access.system_prompt_options(PluginContextScope::Command))
                    .unwrap_or_else(|_| {
                        raw_from_value(
                            &json!({ "cwd": crate::projection::env_cwd_string(context.env()) }),
                        )
                        .expect("fallback prompt options are valid JSON")
                    })
            });
        let hooks = self.hook_snapshot("before_agent_start").await?;
        for hook in &hooks {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let mut event_value = json!({
                "type": "before_agent_start",
                "prompt": prompt,
                "systemPrompt": system_prompt,
                "systemPromptOptions": system_prompt_options,
                "supportsSystemPromptOptions": prompt_state.is_some(),
                "inputMessages": event.input_messages,
                "activeTools": prompt_state.as_ref().map(|state| state.active_tools()).unwrap_or(&event.active_tools),
                "providerId": event.provider_id.as_str(),
                "modelId": event.model_id.as_str(),
            });
            if !images.is_empty() {
                event_value
                    .as_object_mut()
                    .expect("before_agent_start event is an object")
                    .insert("images".to_string(), json!(images));
            }
            let result = match self
                .invoke_hook(
                    "before_agent_start",
                    hook,
                    callback_context.plugin_context_handle(),
                    agent_plugin_context_value(&callback_context),
                    event_value,
                    callback_context.signal(),
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    callback_context.report_hook_failure("before_agent_start", &error);
                    continue;
                }
            };
            if let Some(options) = result.get("__systemPromptOptions")
                && let Some(state) = &prompt_state
            {
                match raw_from_value(options).and_then(|options| state.with_options(options)) {
                    Ok(state) => {
                        system_prompt = state.text().to_string();
                        system_prompt_options = state.options().clone();
                        prompt_state = Some(state);
                    }
                    Err(error) => callback_context.report_hook_error("before_agent_start", error),
                }
            }
            if let Some(error) = result.get("__promptError").and_then(Value::as_str) {
                callback_context.report_hook_error("before_agent_start", error.to_string());
            }
            if let Some(replacement) = result.get("systemPrompt").and_then(Value::as_str) {
                system_prompt = replacement.to_string();
                if let Some(state) = prompt_state.take() {
                    let state = state.with_text(system_prompt.clone());
                    system_prompt_options = state.options().clone();
                    prompt_state = Some(state);
                }
            }
            if let Some(message) = result.get("message") {
                match before_agent_start_message(message) {
                    Ok(message) => messages.push(message),
                    Err(error) => {
                        callback_context.report_hook_error("before_agent_start", error);
                    }
                }
            }
        }
        Ok(BeforeAgentStartPatch {
            prompt_contributions: Vec::new(),
            system_prompt: (prompt_state.is_none() && system_prompt != original_system_prompt)
                .then_some(system_prompt),
            prompt_state,
            messages,
        })
    }

    async fn agent_start(
        &self,
        context: AgentPluginContext,
        _event: AgentStartEvent,
    ) -> Result<(), PluginError> {
        self.notify_hooks("agent_start", &context, json!({ "type": "agent_start" }))
            .await
    }

    async fn agent_end(
        &self,
        context: AgentPluginContext,
        event: AgentEndEvent,
    ) -> Result<(), PluginError> {
        self.notify_hooks(
            "agent_end",
            &context,
            json!({ "type": "agent_end", "messages": event.messages }),
        )
        .await
    }

    async fn agent_settled(
        &self,
        context: AgentPluginContext,
        event: AgentSettledEvent,
    ) -> Result<(), PluginError> {
        self.notify_hooks(
            "agent_settled",
            &context,
            json!({ "type": "agent_settled", "aborted": event.aborted }),
        )
        .await
    }

    async fn turn_start(
        &self,
        context: AgentPluginContext,
        event: TurnStartEvent,
    ) -> Result<(), PluginError> {
        self.notify_hooks(
            "turn_start",
            &context,
            json!({
                "type": "turn_start",
                "turnIndex": event.turn_index,
                "timestamp": event.timestamp_ms,
            }),
        )
        .await
    }

    async fn turn_end(
        &self,
        context: AgentPluginContext,
        event: TurnEndEvent,
    ) -> Result<pi_plugin::BoundaryResult, PluginError> {
        // Standalone Agents have observer semantics and no session entry transaction.
        self.notify_hooks("turn_end", &context, json!({ "type": "turn_end", "turnIndex": event.turn_index, "message": event.message, "toolResults": event.tool_results })).await?;
        Ok(pi_plugin::BoundaryResult::default())
    }

    async fn boundary_hook_count(
        &self,
        _context: AgentPluginContext,
        hook: pi_plugin::AgentHook,
        dispatch_id: u64,
    ) -> Result<usize, PluginError> {
        let hooks = self.hook_snapshot(hook.as_str()).await?;
        let count = hooks.len();
        self.boundary_snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(dispatch_id, hooks);
        Ok(count)
    }

    async fn boundary_hook(
        &self,
        context: AgentPluginContext,
        event: pi_plugin::SessionBoundaryEvent,
        dispatch_id: u64,
        index: usize,
    ) -> Result<pi_plugin::BoundaryResult, PluginError> {
        let name = match &event {
            pi_plugin::SessionBoundaryEvent::TurnEnd(_) => "turn_end",
            pi_plugin::SessionBoundaryEvent::BeforeSettle(_) => "agent_before_settle",
        };
        let hook = self
            .boundary_snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&dispatch_id)
            .and_then(|hooks| hooks.get(index))
            .cloned();
        let Some(hook) = hook else {
            return Ok(pi_plugin::BoundaryResult::default());
        };
        let mut payload = match &event {
            pi_plugin::SessionBoundaryEvent::TurnEnd(turn) => {
                serialize_json_value(&BoundaryTurnEventRef {
                    state: event.state(),
                    event_type: "turn_end",
                    turn_index: turn.turn_index,
                    message: &turn.message,
                    tool_results: &turn.tool_results,
                    message_entry_id: &turn.message_entry_id,
                    tool_result_entry_ids: &turn.tool_result_entry_ids,
                })
            }
            pi_plugin::SessionBoundaryEvent::BeforeSettle(_) => {
                serialize_json_value(&BoundaryBeforeSettleEventRef {
                    state: event.state(),
                    event_type: "agent_before_settle",
                })
            }
        }
        .map_err(|error| hook.failure(name, format!("invalid {name} event payload: {error}")))?;
        // Native contracts retain typed v4 records; only the JS adapter projects Pi's wire view.
        if let Some(entries) = payload["context"]["contextEntries"].as_array_mut() {
            for entry in entries {
                if let Some(source) = entry["sourceEntry"].as_object_mut() {
                    source.remove("seq");
                    if source.get("type").and_then(Value::as_str) == Some("compaction") {
                        let first = source.get("firstKeptEntryId").cloned().unwrap_or_else(|| {
                            source
                                .get("retainedEntryIds")
                                .and_then(Value::as_array)
                                .and_then(|ids| ids.first())
                                .cloned()
                                .unwrap_or(Value::Null)
                        });
                        source.remove("retainedTail");
                        source.remove("retainedEntryIds");
                        source.insert("firstKeptEntryId".into(), first);
                    }
                }
            }
        }
        let context = context
            .for_adapter_plugin(hook.plugin_id.clone())
            .with_diagnostic_source(hook.source_path.clone());
        let mut result = self
            .invoke_hook(
                name,
                &hook,
                context.plugin_context_handle(),
                agent_plugin_context_value(&context),
                payload,
                context.signal(),
            )
            .await?;
        if let Some(error) = result.get("__boundaryError").and_then(Value::as_str) {
            context.report_hook_error(name, error.to_string());
        }
        if result.is_null() {
            return Ok(pi_plugin::BoundaryResult::default());
        }
        let encoded_result = serde_json::to_vec(&result)
            .map_err(|error| hook.failure(name, format!("invalid {name} result: {error}")))?;
        if result
            .get("entries")
            .is_some_and(|entries| !entries.is_array())
        {
            context.report_hook_error(name, "boundary entries must be an array");
            let continue_run = result.get("continue").and_then(Value::as_bool);
            let entries = result
                .as_object_mut()
                .and_then(|result| result.remove("entries"))
                .expect("checked boundary entries field");
            return Ok(pi_plugin::BoundaryResult {
                entries: Some(vec![pi_plugin::SessionBoundaryDraft::invalid(
                    raw_from_value(&entries).map_err(|error| hook.failure(name, error))?,
                )]),
                continue_run,
            });
        }
        deserialize_json(&encoded_result)
            .map_err(|error| hook.failure(name, format!("invalid {name} result: {error}")))
    }

    fn boundary_hook_finished(&self, dispatch_id: u64) {
        self.boundary_snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&dispatch_id);
    }

    async fn message_start(
        &self,
        context: AgentPluginContext,
        event: MessageStartEvent,
    ) -> Result<(), PluginError> {
        self.notify_hooks(
            "message_start",
            &context,
            json!({ "type": "message_start", "message": event.message }),
        )
        .await
    }

    async fn message_update(
        &self,
        context: AgentPluginContext,
        event: MessageUpdateEvent,
    ) -> Result<(), PluginError> {
        self.notify_stream_hooks(&context, event).await
    }

    async fn message_end(
        &self,
        context: AgentPluginContext,
        event: MessageEndEvent,
    ) -> Result<MessageEndPatch, PluginError> {
        if let Some(active_stream) = self
            .active_streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(context.run_id())
        {
            self.lease.release_stream(&active_stream.id);
        }
        let original = event.message;
        let mut message = original.clone();
        let hooks = self.hook_snapshot("message_end").await?;
        for hook in &hooks {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let result = match self
                .invoke_hook(
                    "message_end",
                    hook,
                    callback_context.plugin_context_handle(),
                    agent_plugin_context_value(&callback_context),
                    json!({ "type": "message_end", "message": message }),
                    callback_context.signal(),
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    callback_context.report_hook_failure("message_end", &error);
                    continue;
                }
            };
            let Some(replacement) = result.get("message") else {
                continue;
            };
            let replacement = match message_end_replacement(replacement) {
                Ok(replacement) => replacement,
                Err(error) => {
                    callback_context.report_hook_error("message_end", error);
                    continue;
                }
            };
            if same_message_role(&message, &replacement) {
                message = replacement;
            } else {
                callback_context.report_hook_error(
                    "message_end",
                    "message_end handlers must return a message with the same role",
                );
            }
        }
        Ok(MessageEndPatch {
            message: (message != original).then_some(message),
        })
    }

    async fn tool_execution_start(
        &self,
        context: AgentPluginContext,
        event: ToolExecutionStartEvent,
    ) -> Result<(), PluginError> {
        self.notify_hooks(
            "tool_execution_start",
            &context,
            json!({
                "type": "tool_execution_start",
                "toolCallId": event.tool_call_id.as_str(),
                "toolName": event.tool_name,
                "args": event.args,
            }),
        )
        .await
    }

    async fn tool_execution_update(
        &self,
        context: AgentPluginContext,
        event: ToolExecutionUpdateEvent,
    ) -> Result<(), PluginError> {
        self.notify_hooks(
            "tool_execution_update",
            &context,
            json!({
                "type": "tool_execution_update",
                "toolCallId": event.tool_call_id.as_str(),
                "toolName": event.tool_name,
                "args": event.args,
                "partialResult": tool_result_value(&event.partial_result),
            }),
        )
        .await
    }

    async fn tool_execution_end(
        &self,
        context: AgentPluginContext,
        event: ToolExecutionEndEvent,
    ) -> Result<(), PluginError> {
        let mut payload = json!({
            "type": "tool_execution_end",
            "toolCallId": event.tool_call_id.as_str(),
            "toolName": event.tool_name,
            "result": tool_result_value(&event.result),
            "isError": event.is_error,
        });
        if let Some(duration) = event.duration_ms {
            payload["durationMs"] = json!(duration);
        }
        self.notify_hooks("tool_execution_end", &context, payload)
            .await
    }

    fn context_hook_batch(&self) -> Option<&dyn ContextHookBatch> {
        Some(self.context_batch.as_ref())
    }

    async fn context(
        &self,
        context: AgentPluginContext,
        event: ContextEvent,
    ) -> Result<ContextPatch, PluginError> {
        self.context_batch.context(vec![context], event).await
    }

    async fn tool_call(
        &self,
        context: AgentPluginContext,
        event: ToolCallEvent,
    ) -> Result<ToolCallPatch, PluginError> {
        let original_arguments = event.validated_args;
        let mut arguments = original_arguments.clone();
        let hooks = self.hook_snapshot("tool_call").await?;
        for hook in &hooks {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let result = self
                .invoke_hook(
                    "tool_call",
                    hook,
                    callback_context.plugin_context_handle(),
                    agent_plugin_context_value(&callback_context),
                    json!({
                        "type": "tool_call",
                        "toolCallId": event.tool_call.id.as_str(),
                        "toolName": event.tool_call.name,
                        "input": arguments,
                    }),
                    callback_context.signal(),
                )
                .await?;
            if let Some(input) = result.get("input") {
                arguments =
                    raw_from_value(input).map_err(|error| hook.failure("tool_call", error))?;
            }
            if result.get("block").and_then(Value::as_bool) == Some(true) {
                return Ok(ToolCallPatch {
                    arguments: Some(arguments),
                    block: Some(pi_plugin::ToolCallBlock {
                        reason: result
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("blocked by JavaScript extension")
                            .to_string(),
                        terminate: result
                            .get("terminate")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    }),
                });
            }
        }
        Ok(ToolCallPatch {
            arguments: (arguments.get() != original_arguments.get()).then_some(arguments),
            block: None,
        })
    }

    async fn tool_result(
        &self,
        context: AgentPluginContext,
        event: ToolResultEvent,
    ) -> Result<ToolResultPatch, PluginError> {
        let mut result = event.result;
        let mut aggregate = JsToolResultPatch::default();
        let hooks = self.hook_snapshot("tool_result").await?;
        for hook in &hooks {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let patch = match self
                .invoke_hook(
                    "tool_result",
                    hook,
                    callback_context.plugin_context_handle(),
                    agent_plugin_context_value(&callback_context),
                    {
                        let mut payload = json!({
                            "type": "tool_result",
                            "toolCallId": event.tool_call.id.as_str(),
                            "toolName": event.tool_call.name,
                            "input": event.validated_args,
                            "content": result.content,
                            "structuredContent": result.structured_content,
                            "details": result.details,
                            "usage": result.usage,
                            "addedToolNames": result.added_tool_names,
                            "isError": result.is_error,
                        });
                        if result.structured_content.is_none() {
                            payload
                                .as_object_mut()
                                .expect("event object")
                                .remove("structuredContent");
                        }
                        payload
                    },
                    callback_context.signal(),
                )
                .await
            {
                Ok(patch) => patch,
                Err(error) => {
                    callback_context.report_hook_failure("tool_result", &error);
                    continue;
                }
            };
            let parsed = match serde_json::from_value::<JsToolResultPatch>(patch) {
                Ok(parsed) => parsed,
                Err(error) => {
                    callback_context.report_hook_error(
                        "tool_result",
                        format!("invalid tool result patch: {error}"),
                    );
                    continue;
                }
            };
            parsed.clone().into_core().apply(&mut result);
            aggregate.merge(&parsed);
        }
        Ok(aggregate.into_core())
    }

    async fn session_start(
        &self,
        context: &SessionPluginContext,
        event: &SessionStartEvent,
    ) -> Result<(), PluginError> {
        self.session_notify(
            "session_start",
            context,
            json!({
                "type": "session_start",
                "reason": session_start_reason(event.reason),
                "previousSessionFile": event.previous_session_file,
            }),
        )
        .await
    }

    async fn session_info_changed(
        &self,
        context: &SessionPluginContext,
        event: &SessionInfoChangedEvent,
    ) -> Result<(), PluginError> {
        self.session_notify(
            "session_info_changed",
            context,
            json!({ "type": "session_info_changed", "name": event.name }),
        )
        .await
    }

    async fn model_select(
        &self,
        context: &SessionPluginContext,
        event: &pi_plugin::ModelSelectEvent,
    ) -> Result<(), PluginError> {
        let mut wire = json!({"type":"model_select", "model":event.model, "source":event.source});
        if let Some(previous) = &event.previous_model {
            wire["previousModel"] = json!(previous);
        }
        self.session_notify("model_select", context, wire).await
    }

    async fn thinking_level_select(
        &self,
        context: &SessionPluginContext,
        event: &pi_plugin::ThinkingLevelSelectEvent,
    ) -> Result<(), PluginError> {
        self.session_notify("thinking_level_select", context, json!({
            "type":"thinking_level_select", "level":event.level, "previousLevel":event.previous_level,
        })).await
    }

    async fn user_bash(
        &self,
        context: &SessionPluginContext,
        event: &pi_plugin::UserBashEvent,
    ) -> Result<Option<pi_plugin::UserBashOverride>, PluginError> {
        for hook in self.session_hook_snapshot("user_bash").await? {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let result = self.lease.invoke(
                &hook.callback_id,
                JsInvocationKind::SessionHook,
                json!({"hook":"user_bash", "context":session_context_value(&callback_context), "event": {
                    "type":"user_bash", "command":event.command,
                    "excludeFromContext": event.exclude_from_context,
                    "cwd": event.cwd.as_ref().map(|path| path.to_string_lossy().into_owned()).unwrap_or_else(|| crate::projection::env_cwd_string(callback_context.env())),
                }}),
                callback_context.plugin_context_handle(),
                Some(&event.signal),
            ).await.map_err(|error| hook.failure("user_bash", match error {
                JsInvokeError::Aborted => "JavaScript user bash hook was aborted".into(),
                JsInvokeError::Callback(error) => error.message,
            }))?;
            if result.is_null() {
                continue;
            }
            let result: JsUserBashOverride = serde_json::from_value(result).map_err(|error| {
                hook.failure(
                    "user_bash",
                    invalid_session_result(error).diagnostic_message(),
                )
            })?;
            return Ok(Some(match result {
                JsUserBashOverride::Result { result } => {
                    pi_plugin::UserBashOverride::Result(result)
                }
                JsUserBashOverride::Operations {
                    operations_callback_id,
                } => pi_plugin::UserBashOverride::Operations(Arc::new(JsUserBashOperations {
                    callback_id: operations_callback_id,
                    lease: self.lease.clone(),
                    context: callback_context.plugin_context_handle(),
                })),
            }));
        }
        Ok(None)
    }

    async fn session_before_switch(
        &self,
        context: &SessionPluginContext,
        event: &SessionBeforeSwitchEvent,
    ) -> Result<Option<SessionBeforeSwitchResult>, PluginError> {
        let result = self
            .session_invoke(
                "session_before_switch",
                context,
                json!({
                    "type": "session_before_switch",
                    "reason": session_switch_reason(event.reason),
                    "targetSessionFile": event.target_session_file,
                }),
                None,
                true,
            )
            .await?;
        if result.is_null() {
            return Ok(None);
        }
        let result = serde_json::from_value::<JsSessionBeforeSwitchResult>(result)
            .map_err(invalid_session_result)?;
        Ok(Some(SessionBeforeSwitchResult {
            cancel: result.cancel,
        }))
    }

    async fn session_before_fork(
        &self,
        context: &SessionPluginContext,
        event: &SessionBeforeForkEvent,
    ) -> Result<Option<SessionBeforeForkResult>, PluginError> {
        let result = self
            .session_invoke(
                "session_before_fork",
                context,
                json!({
                    "type": "session_before_fork",
                    "entryId": event.entry_id,
                    "position": session_fork_position(event.position),
                }),
                None,
                true,
            )
            .await?;
        if result.is_null() {
            return Ok(None);
        }
        let result = serde_json::from_value::<JsSessionBeforeForkResult>(result)
            .map_err(invalid_session_result)?;
        Ok(Some(SessionBeforeForkResult {
            cancel: result.cancel,
            skip_conversation_restore: result.skip_conversation_restore,
        }))
    }

    async fn session_before_compact(
        &self,
        context: &SessionPluginContext,
        event: &SessionBeforeCompactEvent,
    ) -> Result<Option<SessionBeforeCompactResult>, PluginError> {
        let preparation = &event.preparation;
        let event_value = serialize_json_value(&JsSessionBeforeCompactEventRef {
            event_type: "session_before_compact",
            preparation: JsCompactionPreparationRef {
                first_kept_entry_id: preparation.first_kept_entry_id.as_deref(),
                messages_to_summarize: &preparation.messages_to_summarize,
                turn_prefix_messages: &preparation.turn_prefix_messages,
                retained_tail: &preparation.retained_tail,
                is_split_turn: preparation.is_split_turn,
                tokens_before: preparation.tokens_before,
                previous_summary: preparation.previous_summary.as_deref(),
                file_operations: JsFileOperationsRef {
                    read: sorted_strings(&preparation.file_ops.read),
                    written: sorted_strings(&preparation.file_ops.written),
                    edited: sorted_strings(&preparation.file_ops.edited),
                },
                settings: &preparation.settings,
            },
            branch_entries: &event.branch_entries,
            custom_instructions: event.custom_instructions.as_deref(),
            reason: event.reason,
            will_retry: event.will_retry,
        })
        .map_err(invalid_session_result)?;
        let result = self
            .session_invoke(
                "session_before_compact",
                context,
                event_value,
                Some(&event.signal),
                true,
            )
            .await?;
        if result.is_null() {
            return Ok(None);
        }
        let result = serde_json::from_value::<JsSessionBeforeCompactResult>(result)
            .map_err(invalid_session_result)?;
        let compaction = result
            .compaction
            .map(|compaction| -> Result<CompactionEntry, PluginError> {
                Ok(CompactionEntry {
                    first_kept_entry_id: compaction.first_kept_entry_id,
                    from_hook: None,
                    system_message: None,
                    retained_entry_ids: Vec::new(),
                    summary: compaction.summary,
                    retained_tail: preparation.retained_tail.clone(),
                    tokens_before: compaction.tokens_before,
                    details: compaction
                        .details
                        .as_ref()
                        .map(raw_from_value)
                        .transpose()
                        .map_err(PluginError::Failure)?,
                    usage: compaction.usage,
                })
            })
            .transpose()?;
        Ok(Some(SessionBeforeCompactResult {
            cancel: result.cancel,
            compaction,
        }))
    }

    async fn session_compact(
        &self,
        context: &SessionPluginContext,
        event: &SessionCompactEvent,
    ) -> Result<(), PluginError> {
        self.session_notify(
            "session_compact",
            context,
            json!({
                "type": "session_compact",
                "compactionEntry": event.compaction_entry,
                "fromExtension": event.from_extension,
                "reason": event.reason,
                "willRetry": event.will_retry,
            }),
        )
        .await
    }

    async fn session_compact_failed(
        &self,
        context: &SessionPluginContext,
        event: &SessionCompactFailedEvent,
    ) -> Result<(), PluginError> {
        self.session_notify(
            "session_compact_failed",
            context,
            json!({
                "type": "session_compact_failed",
                "reason": event.reason,
                "errorMessage": event.error_message,
                "aborted": event.aborted,
                "willRetry": event.will_retry,
                "fromExtension": event.from_extension,
            }),
        )
        .await
    }

    async fn session_shutdown(
        &self,
        context: &SessionPluginContext,
        event: &SessionShutdownEvent,
    ) -> Result<(), PluginError> {
        self.session_notify(
            "session_shutdown",
            context,
            json!({
                "type": "session_shutdown",
                "reason": session_shutdown_reason(event.reason),
                "targetSessionFile": event.target_session_file,
            }),
        )
        .await
    }

    async fn session_before_tree(
        &self,
        context: &SessionPluginContext,
        event: &SessionBeforeTreeEvent,
    ) -> Result<Option<SessionBeforeTreeResult>, PluginError> {
        let preparation = &event.preparation;
        let event_value = serialize_json_value(&JsSessionBeforeTreeEventRef {
            event_type: "session_before_tree",
            preparation: JsTreePreparationRef {
                target_id: preparation.target_id.as_deref(),
                old_leaf_id: preparation.old_leaf_id.as_deref(),
                common_ancestor_id: preparation.common_ancestor_id.as_deref(),
                entries_to_summarize: &preparation.entries_to_summarize,
                user_wants_summary: preparation.user_wants_summary,
                custom_instructions: preparation.custom_instructions.as_deref(),
                replace_instructions: preparation.replace_instructions,
                label: preparation.label.as_deref(),
            },
        })
        .map_err(invalid_session_result)?;
        let result = self
            .session_invoke(
                "session_before_tree",
                context,
                event_value,
                Some(&event.signal),
                true,
            )
            .await?;
        if result.is_null() {
            return Ok(None);
        }
        let result = serde_json::from_value::<JsSessionBeforeTreeResult>(result)
            .map_err(invalid_session_result)?;
        let summary = result
            .summary
            .map(|summary| -> Result<SessionTreeSummary, PluginError> {
                Ok(SessionTreeSummary {
                    summary: summary.summary,
                    details: summary
                        .details
                        .as_ref()
                        .map(raw_from_value)
                        .transpose()
                        .map_err(PluginError::Failure)?,
                    usage: summary.usage,
                })
            })
            .transpose()?;
        Ok(Some(SessionBeforeTreeResult {
            cancel: result.cancel,
            summary,
            custom_instructions: result.custom_instructions,
            replace_instructions: result.replace_instructions,
            label: result.label,
        }))
    }

    async fn session_tree(
        &self,
        context: &SessionPluginContext,
        event: &SessionTreeEvent,
    ) -> Result<(), PluginError> {
        self.session_notify(
            "session_tree",
            context,
            json!({
                "type": "session_tree",
                "newLeafId": event.new_leaf_id,
                "oldLeafId": event.old_leaf_id,
                "summaryEntry": event.summary_entry,
                "fromExtension": event.from_extension,
            }),
        )
        .await
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn tool_result_value(result: &ToolResult) -> Value {
    json!({
        "content": result.content,
        "structuredContent": result.structured_content,
        "details": result.details,
        "usage": result.usage,
        "addedToolNames": result.added_tool_names,
        "isError": result.is_error,
        "terminate": result.terminate,
    })
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum JsUserBashOverride {
    Result {
        result: pi_plugin::UserBashResult,
    },
    Operations {
        #[serde(rename = "operationsCallbackId")]
        operations_callback_id: String,
    },
}

struct JsUserBashOperations {
    callback_id: String,
    lease: Arc<JsGenerationLease>,
    context: PluginContextHandle,
}

struct BashInvocationGuard {
    lease: Arc<JsGenerationLease>,
    invocation_id: String,
    finished: bool,
}

impl Drop for BashInvocationGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.lease.dispatcher.cancel(&self.invocation_id);
        }
    }
}

#[async_trait]
impl pi_plugin::UserBashOperations for JsUserBashOperations {
    async fn execute(
        &self,
        request: pi_plugin::UserBashRequest,
    ) -> Result<Option<i32>, PluginError> {
        let invocation_id = format!(
            "js-invocation-{}",
            NEXT_JS_INVOCATION_ID.fetch_add(1, Ordering::Relaxed)
        );
        let mut guard = BashInvocationGuard {
            lease: self.lease.clone(),
            invocation_id: invocation_id.clone(),
            finished: false,
        };
        let invocation = JsInvocation {
            invocation_id,
            generation_id: self.lease.generation_id.clone(),
            callback_id: self.callback_id.clone(),
            kind: JsInvocationKind::UserBash,
            payload: json!({"command":request.command, "cwd":request.cwd}),
        };
        let result = tokio::select! {
            result = self.lease.dispatcher.invoke_with_bash_output(invocation, self.context.clone(), request.on_data) => result,
            () = request.signal.wait() => return Err(PluginError::Failure("custom shell execution aborted".into())),
        };
        guard.finished = true;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Exit {
            exit_code: Option<i32>,
        }
        let result: Exit = serde_json::from_value(
            result.map_err(|error| PluginError::Failure(error.to_string()))?,
        )
        .map_err(invalid_session_result)?;
        Ok(result.exit_code)
    }
}

impl JsPlugin {
    async fn session_hook_snapshot(
        &self,
        name: &'static str,
    ) -> Result<Vec<JsAgentHook>, PluginError> {
        if self.dynamic_hooks {
            match self.lease.snapshot_hooks(name).await {
                Ok(Some(snapshot)) => {
                    return Ok(snapshot
                        .into_iter()
                        .map(|hook| JsAgentHook {
                            source_path: hook.source_path,
                            plugin_id: PluginId::new(hook.plugin_id),
                            name: name.to_string(),
                            callback_id: hook.callback_id,
                        })
                        .collect());
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(PluginError::Failure(format!(
                        "cannot snapshot JavaScript {name} hooks: {error}"
                    )));
                }
            }
        }
        Ok(self
            .session_hooks
            .iter()
            .filter(|hook| hook.name == name)
            .cloned()
            .collect())
    }

    async fn session_invoke(
        &self,
        name: &'static str,
        context: &SessionPluginContext,
        event: Value,
        signal: Option<&AbortSignal>,
        stop_on_cancel: bool,
    ) -> Result<Value, PluginError> {
        let mut last = Value::Null;
        let hooks = self.session_hook_snapshot(name).await?;
        let mut event = Some(event);
        for (index, hook) in hooks.iter().enumerate() {
            let callback_context = context
                .for_adapter_plugin(hook.plugin_id.clone())
                .with_diagnostic_source(hook.source_path.clone());
            let callback_event = if index + 1 == hooks.len() {
                event.take().expect("last JavaScript session hook event")
            } else {
                event
                    .as_ref()
                    .expect("JavaScript session hook event")
                    .clone()
            };
            let result = match self
                .lease
                .invoke(
                    &hook.callback_id,
                    JsInvocationKind::SessionHook,
                    hook_invocation_payload(
                        name,
                        session_context_value(&callback_context),
                        callback_event,
                    ),
                    callback_context.plugin_context_handle(),
                    signal,
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    callback_context.report_hook_error(
                        name,
                        match error {
                            JsInvokeError::Aborted => {
                                "JavaScript session hook was aborted".to_string()
                            }
                            JsInvokeError::Callback(error) => error.message,
                        },
                    );
                    continue;
                }
            };
            if !result.is_null() {
                let cancelled = result.get("cancel").and_then(Value::as_bool) == Some(true);
                last = result;
                if cancelled && stop_on_cancel {
                    break;
                }
            }
        }
        Ok(last)
    }

    async fn session_notify(
        &self,
        name: &'static str,
        context: &SessionPluginContext,
        event: Value,
    ) -> Result<(), PluginError> {
        self.session_invoke(name, context, event, None, false)
            .await
            .map(drop)
    }
}

fn session_context_value(context: &SessionPluginContext) -> Value {
    let identity = context.identity();
    json!({
        "pluginId": context.plugin_id().as_str(),
        "generation": context.generation(),
        "session": {
            "id": identity.id,
            "path": identity.path,
            "cwd": crate::projection::env_cwd_string(context.env()),
            "workspace": crate::projection::env_workspace_value(context.env()),
            "parentSessionId": identity.parent_session_id,
        },
    })
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsSessionBeforeSwitchResult {
    #[serde(default)]
    cancel: bool,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsSessionBeforeForkResult {
    #[serde(default)]
    cancel: bool,
    #[serde(default)]
    skip_conversation_restore: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsCompactionResult {
    #[serde(default)]
    first_kept_entry_id: Option<String>,
    summary: String,
    tokens_before: u64,
    #[serde(default)]
    details: Option<Value>,
    #[serde(default)]
    usage: Option<Usage>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsSessionBeforeCompactResult {
    #[serde(default)]
    cancel: bool,
    #[serde(default)]
    compaction: Option<JsCompactionResult>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsSessionBeforeTreeResult {
    #[serde(default)]
    cancel: bool,
    #[serde(default)]
    summary: Option<JsSessionTreeSummary>,
    #[serde(default)]
    custom_instructions: Option<String>,
    #[serde(default)]
    replace_instructions: Option<bool>,
    #[serde(default)]
    label: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsSessionTreeSummary {
    summary: String,
    #[serde(default)]
    details: Option<Value>,
    #[serde(default)]
    usage: Option<Usage>,
}

fn invalid_session_result(error: serde_json::Error) -> PluginError {
    PluginError::Failure(format!("invalid JavaScript session hook result: {error}"))
}

fn sorted_strings(values: &HashSet<String>) -> Vec<&str> {
    let mut values = values.iter().map(String::as_str).collect::<Vec<_>>();
    values.sort_unstable();
    values
}

fn session_start_reason(reason: SessionStartReason) -> &'static str {
    match reason {
        SessionStartReason::Startup => "startup",
        SessionStartReason::Reload => "reload",
        SessionStartReason::New => "new",
        SessionStartReason::Resume => "resume",
        SessionStartReason::Fork => "fork",
    }
}

fn session_shutdown_reason(reason: SessionShutdownReason) -> &'static str {
    match reason {
        SessionShutdownReason::Quit => "quit",
        SessionShutdownReason::Reload => "reload",
        SessionShutdownReason::New => "new",
        SessionShutdownReason::Resume => "resume",
        SessionShutdownReason::Fork => "fork",
    }
}

fn session_switch_reason(reason: SessionSwitchReason) -> &'static str {
    match reason {
        SessionSwitchReason::New => "new",
        SessionSwitchReason::Resume => "resume",
    }
}

fn session_fork_position(position: SessionForkPosition) -> &'static str {
    match position {
        SessionForkPosition::Before => "before",
        SessionForkPosition::At => "at",
    }
}
