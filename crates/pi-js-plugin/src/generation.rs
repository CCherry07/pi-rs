//! Generation lifecycle, callback dispatchers, and active JS generation leases.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_core::{AbortSignal, AssistantMessage, AssistantStreamId, Message, PluginId, StreamEvent};
use pi_plugin::{Command, Plugin, PluginContextHandle, Provider, ProviderPlugin, ToolUpdateSink};
use serde_json::{Value, json};

use crate::adapters::{JsAgentHook, JsCommand, JsContextHooks, JsPlugin, JsProviderPlugin, JsTool};
use crate::manifest::{
    JsAgentPluginManifest, JsContextHookBatchInvocation, JsContextHookBatchResult,
    JsContextReplacement, JsDiscoveredResources, JsExtensionDiagnostic, JsGenerationManifest,
    JsGenerationRequest, JsHookBatchCallback, JsHookBatchError, JsHookBatchInvocation,
    JsHookBatchResult, JsHookSnapshot, JsInvocation, JsInvocationKind, JsMcpServerRegistration,
    JsProjectTrustOutcome, JsProjectTrustRequest, JsProviderRegistration, JsProviderStreamSink,
    JsStreamHookBatchInvocation, is_batched_agent_observer, validate_manifest,
};
use crate::{NEXT_JS_INVOCATION_ID, custom_provider};

#[async_trait]
pub trait JsProviderCredentialResolver: Send + Sync {
    async fn resolve_api_key(
        &self,
        signal: &AbortSignal,
    ) -> Result<Option<String>, pi_plugin::ProviderError>;

    async fn is_available(&self, signal: &AbortSignal) -> Result<bool, pi_plugin::ProviderError> {
        Ok(self.resolve_api_key(signal).await?.is_some())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("JavaScript callback failed: {message}")]
pub struct JsCallbackError {
    pub message: String,
}

impl JsCallbackError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

#[async_trait]
pub trait JsCallbackDispatcher: Send + Sync {
    async fn snapshot_hooks(
        &self,
        _generation_id: &str,
        _hook: &str,
    ) -> Result<Option<Vec<JsHookSnapshot>>, JsCallbackError> {
        Ok(None)
    }

    async fn invoke(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
    ) -> Result<Value, JsCallbackError>;

    async fn invoke_with_tool_updates(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
        _updates: ToolUpdateSink,
    ) -> Result<Value, JsCallbackError> {
        self.invoke(invocation, context).await
    }

    async fn invoke_with_bash_output(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
        _output: pi_plugin::BashOutputSink,
    ) -> Result<Value, JsCallbackError> {
        self.invoke(invocation, context).await
    }

    async fn invoke_provider_stream(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
        _sink: JsProviderStreamSink,
    ) -> Result<Value, JsCallbackError> {
        self.invoke(invocation, context).await
    }

    async fn invoke_context_hook_batch(
        &self,
        invocation: JsContextHookBatchInvocation,
        context: PluginContextHandle,
    ) -> Result<JsContextHookBatchResult, JsCallbackError> {
        let mut result = JsContextHookBatchResult {
            processed: 0,
            replacement: None,
            errors: Vec::new(),
        };
        for callback in invocation.callbacks {
            let response = self
                .invoke(
                    JsInvocation {
                        invocation_id: invocation.invocation_id.clone(),
                        generation_id: invocation.generation_id.clone(),
                        callback_id: callback.callback_id.clone(),
                        kind: JsInvocationKind::AgentHook,
                        payload: json!({ "hook": "context", "context": callback.context,
                    "event": { "type": "context", "messages": invocation.messages } }),
                    },
                    context.clone(),
                )
                .await;
            result.processed += 1;
            match response {
                Ok(response) => {
                    if let Some(messages) = response.get("messages") {
                        result.replacement = Some(JsContextReplacement {
                            messages: messages.clone(),
                        });
                        break;
                    }
                }
                Err(error) => result.errors.push(JsHookBatchError {
                    callback_id: callback.callback_id,
                    message: error.message,
                }),
            }
        }
        Ok(result)
    }

    /// Executes observer hooks in registration order. Dispatchers that cross
    /// a process or language seam can override this to encode the shared event
    /// once; the default keeps lightweight in-process adapters compatible.
    async fn invoke_hook_batch(
        &self,
        invocation: JsHookBatchInvocation,
        context: PluginContextHandle,
    ) -> Result<JsHookBatchResult, JsCallbackError> {
        let mut errors = Vec::new();
        for callback in invocation.callbacks {
            let callback_id = callback.callback_id;
            let result = self
                .invoke(
                    JsInvocation {
                        invocation_id: invocation.invocation_id.clone(),
                        generation_id: invocation.generation_id.clone(),
                        callback_id: callback_id.clone(),
                        kind: JsInvocationKind::AgentHook,
                        payload: json!({
                            "hook": invocation.hook.clone(),
                            "context": callback.context,
                            "event": invocation.event.clone(),
                        }),
                    },
                    context.clone(),
                )
                .await;
            if let Err(error) = result {
                errors.push(JsHookBatchError {
                    callback_id,
                    message: error.message,
                });
            }
        }
        Ok(JsHookBatchResult { errors })
    }

    async fn invoke_stream_hook_batch(
        &self,
        invocation: JsStreamHookBatchInvocation,
        context: PluginContextHandle,
    ) -> Result<JsHookBatchResult, JsCallbackError> {
        let event = json!({
            "type": "message_update",
            "streamId": invocation.stream_id,
            "initialMessage": invocation.initial_message,
            "update": invocation.update,
        });
        self.invoke_hook_batch(
            JsHookBatchInvocation {
                invocation_id: invocation.invocation_id,
                generation_id: invocation.generation_id,
                hook: "message_update".to_string(),
                callbacks: invocation.callbacks.to_vec(),
                event,
            },
            context,
        )
        .await
    }

    fn cancel(&self, _invocation_id: &str) {}

    fn release_stream(&self, _generation_id: &str, _stream_id: &str) {}

    fn retire_generation(&self, _generation_id: &str) {}
}

#[async_trait]
pub trait JsPluginHost: JsCallbackDispatcher {
    async fn prepare_generation(
        &self,
        request: JsGenerationRequest,
    ) -> Result<JsGenerationManifest, JsCallbackError>;

    async fn evaluate_project_trust(
        &self,
        _request: JsProjectTrustRequest,
    ) -> Result<JsProjectTrustOutcome, JsCallbackError> {
        Ok(JsProjectTrustOutcome::default())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum JsPluginError {
    #[error("invalid JavaScript plugin manifest: {0}")]
    InvalidManifest(String),
}

pub struct JsPluginGeneration {
    lease: Arc<JsGenerationLease>,
    plugins: Vec<Arc<dyn Plugin>>,
    provider_plugins: Vec<Arc<dyn ProviderPlugin>>,
    provider_registrations: Vec<JsProviderRegistration>,
    provider_resolvers: custom_provider::SharedProviderResolvers,
    custom_providers: Vec<Arc<custom_provider::JsCustomProvider>>,
    mcp_server_registrations: Vec<JsMcpServerRegistration>,
    discovered_resources: JsDiscoveredResources,
    diagnostics: Vec<JsExtensionDiagnostic>,
    command_names: HashSet<String>,
}

impl JsPluginGeneration {
    pub fn prepare_with_host(
        manifest: JsGenerationManifest,
        host: Arc<dyn JsPluginHost>,
    ) -> Result<Self, JsPluginError> {
        Self::prepare(manifest, Arc::new(HostCallbackDispatcher { host }))
    }

    pub fn prepare(
        manifest: JsGenerationManifest,
        dispatcher: Arc<dyn JsCallbackDispatcher>,
    ) -> Result<Self, JsPluginError> {
        let JsGenerationManifest {
            generation_id,
            dynamic_hooks,
            agent_plugins,
            provider_plugins,
            provider_registrations,
            mcp_server_registrations,
            session_plugins,
            discovered_resources,
            diagnostics,
        } = manifest;
        let lease = Arc::new(JsGenerationLease {
            generation_id,
            dispatcher,
        });
        validate_manifest(
            &lease.generation_id,
            &agent_plugins,
            &provider_plugins,
            &provider_registrations,
            &mcp_server_registrations,
            &session_plugins,
        )?;
        let context_batch = Arc::new(JsContextHooks {
            lease: Arc::clone(&lease),
            dynamic_hooks,
            hooks: agent_plugins
                .iter()
                .map(|plugin| {
                    let plugin_id = PluginId::new(plugin.id.clone());
                    let hooks = plugin
                        .hooks
                        .iter()
                        .filter(|hook| hook.name == "context")
                        .map(|hook| JsAgentHook {
                            source_path: None,
                            plugin_id: plugin_id.clone(),
                            name: hook.name.clone(),
                            callback_id: hook.callback_id.clone(),
                        })
                        .collect();
                    (plugin_id, hooks)
                })
                .collect(),
        });
        // JavaScript extensions are one contiguous generation contribution.
        // Route only observer hooks through the first adapter so callbacks can
        // share one encoded event and one host crossing. Chained/mutating hooks
        // remain on their owning adapter and retain the typed driver semantics.
        let mut generation_observer_hooks = Some(
            agent_plugins
                .iter()
                .flat_map(|plugin| {
                    let plugin_id = PluginId::new(plugin.id.clone());
                    plugin
                        .hooks
                        .iter()
                        .filter(|hook| is_batched_agent_observer(&hook.name))
                        .map(move |hook| JsAgentHook {
                            source_path: None,
                            plugin_id: plugin_id.clone(),
                            name: hook.name.clone(),
                            callback_id: hook.callback_id.clone(),
                        })
                })
                .collect::<Vec<_>>(),
        );
        let mut generation_dynamic_hooks = dynamic_hooks.then(|| {
            agent_plugins
                .iter()
                .flat_map(|plugin| {
                    let plugin_id = PluginId::new(plugin.id.clone());
                    plugin.hooks.iter().map(move |hook| JsAgentHook {
                        source_path: None,
                        plugin_id: plugin_id.clone(),
                        name: hook.name.clone(),
                        callback_id: hook.callback_id.clone(),
                    })
                })
                .collect::<Vec<_>>()
        });
        let mut agent_plugins = agent_plugins;
        let mut session_hooks = std::collections::HashMap::new();
        let mut session_position = 0;
        for session in session_plugins {
            if let Some(index) = agent_plugins
                .iter()
                .position(|agent| agent.id == session.id)
            {
                if index < session_position {
                    return Err(JsPluginError::InvalidManifest(
                        "Agent and Session plugin orders conflict".into(),
                    ));
                }
                session_position = index + 1;
            } else {
                agent_plugins.insert(
                    session_position,
                    JsAgentPluginManifest {
                        id: session.id.clone(),
                        tools: Vec::new(),
                        commands: Vec::new(),
                        hooks: Vec::new(),
                    },
                );
                session_position += 1;
            }
            let plugin_id = PluginId::new(session.id.clone());
            session_hooks.insert(
                session.id,
                session
                    .hooks
                    .into_iter()
                    .map(|hook| JsAgentHook {
                        source_path: None,
                        plugin_id: plugin_id.clone(),
                        name: hook.name,
                        callback_id: hook.callback_id,
                    })
                    .collect::<Vec<_>>(),
            );
        }
        let mut generation_session_hooks = dynamic_hooks.then(|| {
            agent_plugins
                .iter()
                .flat_map(|plugin| session_hooks.get(&plugin.id).cloned().unwrap_or_default())
                .collect::<Vec<_>>()
        });
        let command_names: HashSet<String> = agent_plugins
            .iter()
            .flat_map(|plugin| plugin.commands.iter())
            .map(|command| command.invocation_name.clone())
            .collect();
        let agent_plugins = agent_plugins
            .into_iter()
            .enumerate()
            .map(|(index, plugin)| {
                let JsAgentPluginManifest {
                    id,
                    tools,
                    commands,
                    hooks,
                } = plugin;
                let mut session_hooks = session_hooks.remove(&id).unwrap_or_default();
                let plugin_id = PluginId::new(id);
                let tools = tools
                    .into_iter()
                    .map(|tool| Arc::new(JsTool::new(tool, Arc::clone(&lease))))
                    .collect();
                let commands = commands
                    .into_iter()
                    .map(|command| {
                        Arc::new(JsCommand::new(command, Arc::clone(&lease))) as Arc<dyn Command>
                    })
                    .collect();
                let mut hooks = if dynamic_hooks {
                    if index == 0 {
                        generation_dynamic_hooks.take().unwrap_or_default()
                    } else {
                        Vec::new()
                    }
                } else {
                    hooks
                        .into_iter()
                        .filter(|hook| !is_batched_agent_observer(&hook.name))
                        .map(|hook| JsAgentHook {
                            source_path: None,
                            plugin_id: plugin_id.clone(),
                            name: hook.name,
                            callback_id: hook.callback_id,
                        })
                        .collect::<Vec<_>>()
                };
                if dynamic_hooks {
                    session_hooks = if index == 0 {
                        generation_session_hooks.take().unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                } else if index == 0 {
                    hooks.extend(generation_observer_hooks.take().unwrap_or_default());
                }
                Arc::new(JsPlugin {
                    id: plugin_id,
                    session_hooks,
                    tools,
                    commands,
                    hooks,
                    dynamic_hooks: dynamic_hooks && index == 0,
                    context_batch: Arc::clone(&context_batch),
                    lease: Arc::clone(&lease),
                    active_streams: Mutex::new(HashMap::new()),
                    boundary_snapshots: Mutex::new(HashMap::new()),
                }) as Arc<dyn Plugin>
            })
            .collect();
        let mut provider_plugins = if dynamic_hooks {
            provider_plugins
                .first()
                .map(|first| {
                    let hooks = provider_plugins
                        .iter()
                        .flat_map(|plugin| {
                            let plugin_id = PluginId::new(plugin.id.clone());
                            plugin.hooks.iter().map(move |hook| JsAgentHook {
                                source_path: None,
                                plugin_id: plugin_id.clone(),
                                name: hook.name.clone(),
                                callback_id: hook.callback_id.clone(),
                            })
                        })
                        .collect();
                    vec![Arc::new(JsProviderPlugin {
                        id: PluginId::new(first.id.clone()),
                        hooks,
                        dynamic_hooks: true,
                        lease: Arc::clone(&lease),
                    }) as Arc<dyn ProviderPlugin>]
                })
                .unwrap_or_default()
        } else {
            provider_plugins
                .into_iter()
                .map(|plugin| {
                    let plugin_id = PluginId::new(plugin.id);
                    let hooks = plugin
                        .hooks
                        .into_iter()
                        .map(|hook| JsAgentHook {
                            source_path: None,
                            plugin_id: plugin_id.clone(),
                            name: hook.name,
                            callback_id: hook.callback_id,
                        })
                        .collect();
                    Arc::new(JsProviderPlugin {
                        id: plugin_id,
                        hooks,
                        dynamic_hooks: false,
                        lease: Arc::clone(&lease),
                    }) as Arc<dyn ProviderPlugin>
                })
                .collect()
        };
        let provider_resolvers: custom_provider::SharedProviderResolvers =
            Arc::new(std::sync::RwLock::new(std::collections::BTreeMap::new()));
        let (custom_provider_plugin, custom_providers) =
            custom_provider::JsCustomProvidersPlugin::from_registrations(
                &provider_registrations,
                &lease,
                &provider_resolvers,
            );
        if let Some(plugin) = custom_provider_plugin {
            provider_plugins.push(plugin);
        }

        Ok(Self {
            lease,
            plugins: agent_plugins,
            provider_plugins,
            provider_registrations,
            provider_resolvers,
            custom_providers,
            mcp_server_registrations,
            discovered_resources,
            diagnostics,
            command_names,
        })
    }

    pub fn set_provider_credential_resolver(
        &self,
        provider_id: pi_core::ProviderId,
        resolver: Arc<dyn JsProviderCredentialResolver>,
        available: bool,
    ) {
        self.provider_resolvers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(provider_id.clone(), resolver);
        for provider in &self.custom_providers {
            if provider.id() == provider_id {
                provider.set_available(available);
            }
        }
    }

    pub fn provider_callback_client(&self) -> JsProviderCallbackClient {
        JsProviderCallbackClient {
            lease: Arc::clone(&self.lease),
        }
    }

    pub async fn invoke_provider_oauth_refresh(
        &self,
        callback_id: &str,
        credentials: Value,
    ) -> Result<Value, JsCallbackError> {
        self.provider_callback_client()
            .invoke_oauth_refresh(callback_id, credentials)
            .await
    }

    pub async fn invoke_provider_oauth_get_api_key(
        &self,
        callback_id: &str,
        credentials: Value,
    ) -> Result<String, JsCallbackError> {
        self.provider_callback_client()
            .invoke_oauth_get_api_key(callback_id, credentials)
            .await
    }

    pub async fn invoke_provider_refresh_models(
        &self,
        callback_id: &str,
        payload: Value,
    ) -> Result<Value, JsCallbackError> {
        self.provider_callback_client()
            .invoke_refresh_models(callback_id, payload)
            .await
    }

    pub fn plugins(&self) -> Vec<Arc<dyn Plugin>> {
        self.plugins.clone()
    }

    pub fn provider_plugins(&self) -> Vec<Arc<dyn ProviderPlugin>> {
        self.provider_plugins.clone()
    }

    pub fn provider_registrations(&self) -> &[JsProviderRegistration] {
        &self.provider_registrations
    }

    pub fn mcp_server_registrations(&self) -> &[JsMcpServerRegistration] {
        &self.mcp_server_registrations
    }

    pub fn discovered_resources(&self) -> &JsDiscoveredResources {
        &self.discovered_resources
    }

    pub fn diagnostics(&self) -> &[JsExtensionDiagnostic] {
        &self.diagnostics
    }

    pub fn has_command(&self, name: &str) -> bool {
        self.command_names.contains(name)
    }
}

#[derive(Clone)]
pub struct JsProviderCallbackClient {
    lease: Arc<JsGenerationLease>,
}

impl JsProviderCallbackClient {
    pub async fn invoke_oauth_refresh(
        &self,
        callback_id: &str,
        credentials: Value,
    ) -> Result<Value, JsCallbackError> {
        self.invoke(
            callback_id,
            JsInvocationKind::ProviderOAuth,
            json!({ "operation": "refreshToken", "credentials": credentials }),
        )
        .await
    }

    pub async fn invoke_oauth_get_api_key(
        &self,
        callback_id: &str,
        credentials: Value,
    ) -> Result<String, JsCallbackError> {
        let value = self
            .invoke(
                callback_id,
                JsInvocationKind::ProviderOAuth,
                json!({ "operation": "getApiKey", "credentials": credentials }),
            )
            .await?;
        value
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| JsCallbackError::new("oauth.getApiKey must return a string"))
    }

    pub async fn invoke_refresh_models(
        &self,
        callback_id: &str,
        payload: Value,
    ) -> Result<Value, JsCallbackError> {
        self.invoke(
            callback_id,
            JsInvocationKind::ProviderRefreshModels,
            payload,
        )
        .await
    }

    async fn invoke(
        &self,
        callback_id: &str,
        kind: JsInvocationKind,
        payload: Value,
    ) -> Result<Value, JsCallbackError> {
        self.lease
            .invoke(
                callback_id,
                kind,
                payload,
                pi_plugin::PluginContextEpoch::unavailable()
                    .handle(pi_plugin::PluginContextScope::Base),
                None,
            )
            .await
            .map_err(|error| match error {
                JsInvokeError::Aborted => JsCallbackError::new("provider callback aborted"),
                JsInvokeError::Callback(error) => error,
            })
    }
}

struct HostCallbackDispatcher {
    host: Arc<dyn JsPluginHost>,
}

#[async_trait]
impl JsCallbackDispatcher for HostCallbackDispatcher {
    async fn snapshot_hooks(
        &self,
        generation_id: &str,
        hook: &str,
    ) -> Result<Option<Vec<JsHookSnapshot>>, JsCallbackError> {
        self.host.snapshot_hooks(generation_id, hook).await
    }

    async fn invoke(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
    ) -> Result<Value, JsCallbackError> {
        self.host.invoke(invocation, context).await
    }

    async fn invoke_with_tool_updates(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
        updates: ToolUpdateSink,
    ) -> Result<Value, JsCallbackError> {
        self.host
            .invoke_with_tool_updates(invocation, context, updates)
            .await
    }

    async fn invoke_with_bash_output(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
        output: pi_plugin::BashOutputSink,
    ) -> Result<Value, JsCallbackError> {
        self.host
            .invoke_with_bash_output(invocation, context, output)
            .await
    }

    async fn invoke_provider_stream(
        &self,
        invocation: JsInvocation,
        context: PluginContextHandle,
        sink: JsProviderStreamSink,
    ) -> Result<Value, JsCallbackError> {
        self.host
            .invoke_provider_stream(invocation, context, sink)
            .await
    }

    async fn invoke_hook_batch(
        &self,
        invocation: JsHookBatchInvocation,
        context: PluginContextHandle,
    ) -> Result<JsHookBatchResult, JsCallbackError> {
        self.host.invoke_hook_batch(invocation, context).await
    }

    async fn invoke_context_hook_batch(
        &self,
        invocation: JsContextHookBatchInvocation,
        context: PluginContextHandle,
    ) -> Result<JsContextHookBatchResult, JsCallbackError> {
        self.host
            .invoke_context_hook_batch(invocation, context)
            .await
    }

    async fn invoke_stream_hook_batch(
        &self,
        invocation: JsStreamHookBatchInvocation,
        context: PluginContextHandle,
    ) -> Result<JsHookBatchResult, JsCallbackError> {
        self.host
            .invoke_stream_hook_batch(invocation, context)
            .await
    }

    fn cancel(&self, invocation_id: &str) {
        self.host.cancel(invocation_id);
    }

    fn release_stream(&self, generation_id: &str, stream_id: &str) {
        self.host.release_stream(generation_id, stream_id);
    }

    fn retire_generation(&self, generation_id: &str) {
        self.host.retire_generation(generation_id);
    }
}

pub(crate) struct JsGenerationLease {
    pub(crate) generation_id: String,
    pub(crate) dispatcher: Arc<dyn JsCallbackDispatcher>,
}

pub(crate) enum JsInvokeError {
    Aborted,
    Callback(JsCallbackError),
}

impl JsGenerationLease {
    pub(crate) async fn snapshot_hooks(
        &self,
        hook: &str,
    ) -> Result<Option<Vec<JsHookSnapshot>>, JsCallbackError> {
        self.dispatcher
            .snapshot_hooks(&self.generation_id, hook)
            .await
    }

    pub(crate) async fn invoke(
        &self,
        callback_id: &str,
        kind: JsInvocationKind,
        payload: Value,
        context: PluginContextHandle,
        abort_signal: Option<&AbortSignal>,
    ) -> Result<Value, JsInvokeError> {
        self.invoke_inner(callback_id, kind, payload, context, abort_signal, None)
            .await
    }

    pub(crate) async fn invoke_tool(
        &self,
        callback_id: &str,
        payload: Value,
        context: PluginContextHandle,
        abort_signal: &AbortSignal,
        updates: ToolUpdateSink,
    ) -> Result<Value, JsInvokeError> {
        self.invoke_inner(
            callback_id,
            JsInvocationKind::Tool,
            payload,
            context,
            Some(abort_signal),
            Some(updates),
        )
        .await
    }

    pub(crate) async fn invoke_hook_batch(
        &self,
        hook: &'static str,
        callbacks: Vec<JsHookBatchCallback>,
        event: Value,
        context: PluginContextHandle,
        abort_signal: &AbortSignal,
    ) -> Result<JsHookBatchResult, JsInvokeError> {
        let invocation_id = format!(
            "js-invocation-{}",
            NEXT_JS_INVOCATION_ID.fetch_add(1, Ordering::Relaxed)
        );
        let invocation = JsHookBatchInvocation {
            invocation_id: invocation_id.clone(),
            generation_id: self.generation_id.clone(),
            hook: hook.to_string(),
            callbacks,
            event,
        };
        tokio::select! {
            response = self.dispatcher.invoke_hook_batch(invocation, context) => {
                response.map_err(JsInvokeError::Callback)
            }
            () = abort_signal.wait() => {
                self.dispatcher.cancel(&invocation_id);
                Err(JsInvokeError::Aborted)
            }
        }
    }

    pub(crate) async fn invoke_stream_hook_batch(
        &self,
        callbacks: Arc<[JsHookBatchCallback]>,
        stream_id: String,
        initial_message: Option<AssistantMessage>,
        update: Arc<StreamEvent>,
        context: PluginContextHandle,
        abort_signal: &AbortSignal,
    ) -> Result<JsHookBatchResult, JsInvokeError> {
        let invocation_id = format!(
            "js-invocation-{}",
            NEXT_JS_INVOCATION_ID.fetch_add(1, Ordering::Relaxed)
        );
        let invocation = JsStreamHookBatchInvocation {
            invocation_id: invocation_id.clone(),
            generation_id: self.generation_id.clone(),
            callbacks,
            stream_id,
            initial_message: initial_message.map(Box::new),
            update,
        };
        tokio::select! {
            response = self.dispatcher.invoke_stream_hook_batch(invocation, context) => {
                response.map_err(JsInvokeError::Callback)
            }
            () = abort_signal.wait() => {
                self.dispatcher.cancel(&invocation_id);
                Err(JsInvokeError::Aborted)
            }
        }
    }

    pub(crate) async fn invoke_context_hook_batch(
        &self,
        callbacks: Vec<JsHookBatchCallback>,
        messages: Arc<Vec<Message>>,
        context: PluginContextHandle,
        signal: &AbortSignal,
    ) -> Result<JsContextHookBatchResult, JsInvokeError> {
        let invocation_id = format!(
            "js-invocation-{}",
            NEXT_JS_INVOCATION_ID.fetch_add(1, Ordering::Relaxed)
        );
        let invocation = JsContextHookBatchInvocation {
            invocation_id: invocation_id.clone(),
            generation_id: self.generation_id.clone(),
            callbacks,
            messages,
        };
        tokio::select! {
            result = self.dispatcher.invoke_context_hook_batch(invocation, context) => result.map_err(JsInvokeError::Callback),
            () = signal.wait() => {
                self.dispatcher.cancel(&invocation_id);
                Err(JsInvokeError::Aborted)
            }
        }
    }

    pub(crate) fn release_stream(&self, stream_id: &AssistantStreamId) {
        self.dispatcher
            .release_stream(&self.generation_id, stream_id.as_str());
    }

    async fn invoke_inner(
        &self,
        callback_id: &str,
        kind: JsInvocationKind,
        payload: Value,
        context: PluginContextHandle,
        abort_signal: Option<&AbortSignal>,
        updates: Option<ToolUpdateSink>,
    ) -> Result<Value, JsInvokeError> {
        let invocation_id = format!(
            "js-invocation-{}",
            NEXT_JS_INVOCATION_ID.fetch_add(1, Ordering::Relaxed)
        );
        let invocation = JsInvocation {
            invocation_id: invocation_id.clone(),
            generation_id: self.generation_id.clone(),
            callback_id: callback_id.to_string(),
            kind,
            payload,
        };
        let response = async {
            match updates {
                Some(updates) => {
                    self.dispatcher
                        .invoke_with_tool_updates(invocation, context, updates)
                        .await
                }
                None => self.dispatcher.invoke(invocation, context).await,
            }
        };
        if let Some(signal) = abort_signal {
            tokio::select! {
                response = response => {
                    response.map_err(JsInvokeError::Callback)
                }
                () = signal.wait() => {
                    self.dispatcher.cancel(&invocation_id);
                    Err(JsInvokeError::Aborted)
                }
            }
        } else {
            response.await.map_err(JsInvokeError::Callback)
        }
    }
}

impl Drop for JsGenerationLease {
    fn drop(&mut self) {
        self.dispatcher.retire_generation(&self.generation_id);
    }
}
