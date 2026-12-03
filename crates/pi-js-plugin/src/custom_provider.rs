use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};

use async_trait::async_trait;
use futures_core::Stream;
use pi_core::{
    AbortSignal, AnyModelSpec, ModelCost, ModelId, ModelInput, ModelSpec, ModelType, PluginId,
    ProviderId, StreamEvent,
};
use pi_plugin::{
    CacheRetention, PluginContextEpoch, PluginContextScope, Provider, ProviderAvailability,
    ProviderCallContext, ProviderError, ProviderPlugin, ProviderRegisterContext, ProviderRequest,
    ProviderStream,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{
    JsGenerationLease, JsInvocation, JsInvocationKind, JsProviderCredentialResolver,
    JsProviderRegistration, JsProviderStreamSink, NEXT_JS_INVOCATION_ID,
};

pub(crate) type SharedProviderResolvers =
    Arc<RwLock<BTreeMap<ProviderId, Arc<dyn JsProviderCredentialResolver>>>>;

pub(crate) struct JsCustomProvider {
    id: ProviderId,
    display_name: String,
    stream_callback_id: String,
    api_key_config: Option<String>,
    default_api: String,
    default_base_url: Option<String>,
    headers: BTreeMap<String, String>,
    models: Vec<ModelSpec>,
    raw_models: BTreeMap<ModelId, Value>,
    model_headers: BTreeMap<ModelId, BTreeMap<String, String>>,
    has_models_array: bool,
    available: AtomicBool,
    resolvers: SharedProviderResolvers,
    lease: Arc<JsGenerationLease>,
}

impl JsCustomProvider {
    fn from_registration(
        registration: &JsProviderRegistration,
        lease: Arc<JsGenerationLease>,
        resolvers: SharedProviderResolvers,
    ) -> Option<Arc<Self>> {
        let stream_callback_id = registration.stream_simple_callback_id.clone()?;
        let id = ProviderId::new(registration.name.clone());
        let config = &registration.config;
        let display_name = config
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| registration.name.clone());
        let default_api = config
            .get("api")
            .and_then(Value::as_str)
            .unwrap_or("custom")
            .to_string();
        let default_base_url = config
            .get("baseUrl")
            .and_then(Value::as_str)
            .map(str::to_string);
        let api_key_config = config
            .get("apiKey")
            .and_then(Value::as_str)
            .map(str::to_string);
        let headers = parse_string_map(config.get("headers"));
        let has_models_array = config.get("models").is_some_and(Value::is_array);
        let mut models = Vec::new();
        let mut raw_models = BTreeMap::new();
        let mut model_headers = BTreeMap::new();

        if let Some(entries) = config.get("models").and_then(Value::as_array) {
            for entry in entries {
                let Some(model_id_str) = entry.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if model_id_str.trim().is_empty() {
                    continue;
                }
                let model_id = ModelId::new(model_id_str.to_string());
                let name = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(model_id_str)
                    .to_string();
                let api = entry
                    .get("api")
                    .and_then(Value::as_str)
                    .unwrap_or(&default_api)
                    .to_string();
                let base_url = entry
                    .get("baseUrl")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| default_base_url.clone());

                let mut spec = ModelSpec::new(id.clone(), model_id.clone(), name, api);
                spec.base_url = base_url.clone();
                if let Some(reasoning) = entry.get("reasoning").and_then(Value::as_bool) {
                    spec.reasoning = reasoning;
                }
                if let Some(inputs) = parse_model_inputs(entry.get("input")) {
                    spec.input = inputs;
                }
                if let Some(cost) = parse_model_cost(entry.get("cost")) {
                    spec.cost = cost;
                }
                if let Some(context_window) = entry.get("contextWindow").and_then(Value::as_u64) {
                    spec.context_window = context_window;
                }
                if let Some(max_tokens) = entry.get("maxTokens").and_then(Value::as_u64) {
                    spec.max_tokens = max_tokens;
                }
                if let Some(thinking_map) = entry
                    .get("thinkingLevelMap")
                    .and_then(|value| serde_json::from_value(value.clone()).ok())
                {
                    spec.thinking_level_map = thinking_map;
                }
                if let Some(sampling) = entry
                    .get("samplingParams")
                    .and_then(|value| serde_json::from_value(value.clone()).ok())
                {
                    spec.sampling_params = sampling;
                }
                if let Some(compat) = entry.get("compat").filter(|value| !value.is_null())
                    && let Ok(raw) = crate::raw_from_value(compat)
                {
                    spec.compat = Some(raw);
                }

                let per_model_headers = parse_string_map(entry.get("headers"));
                if !per_model_headers.is_empty() {
                    model_headers.insert(model_id.clone(), per_model_headers);
                }

                let mut merged_raw = serde_json::to_value(&spec).unwrap_or_else(|_| entry.clone());
                if let (Some(target), Some(source)) =
                    (merged_raw.as_object_mut(), entry.as_object())
                {
                    for (key, value) in source {
                        target.entry(key.clone()).or_insert_with(|| value.clone());
                    }
                    target.insert("provider".to_string(), Value::String(id.to_string()));
                }
                raw_models.insert(model_id, merged_raw);
                models.push(spec);
            }
        }

        let initially_available = if let Some(configured) = api_key_config.as_deref() {
            resolve_inline_api_key(configured).is_some()
        } else {
            registration.oauth.is_none()
        };

        Some(Arc::new(Self {
            id,
            display_name,
            stream_callback_id,
            api_key_config,
            default_api,
            default_base_url,
            headers,
            models,
            raw_models,
            model_headers,
            has_models_array,
            available: AtomicBool::new(initially_available),
            resolvers,
            lease,
        }))
    }

    fn credential_resolver(&self) -> Option<Arc<dyn JsProviderCredentialResolver>> {
        self.resolvers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&self.id)
            .cloned()
    }

    pub(crate) fn set_available(&self, available: bool) {
        self.available.store(available, Ordering::Release);
    }

    async fn resolve_api_key(&self, signal: &AbortSignal) -> Result<Option<String>, ProviderError> {
        if let Some(resolver) = self.credential_resolver()
            && let Some(key) = resolver.resolve_api_key(signal).await?
        {
            return Ok(Some(key));
        }
        Ok(self
            .api_key_config
            .as_deref()
            .and_then(resolve_inline_api_key))
    }

    fn model_json(&self, request: &ProviderRequest) -> Value {
        if let Some(existing) = self.raw_models.get(&request.model) {
            return existing.clone();
        }
        if let Some(spec) = &request.model_spec {
            return serde_json::to_value(spec).unwrap_or_else(|_| json!({ "id": request.model }));
        }
        json!({
            "id": request.model,
            "name": request.model,
            "provider": self.id,
            "api": self.default_api,
            "baseUrl": self.default_base_url,
        })
    }

    fn merged_headers(&self, request: &ProviderRequest) -> BTreeMap<String, String> {
        let mut headers = self.headers.clone();
        if let Some(model_headers) = self.model_headers.get(&request.model) {
            headers.extend(model_headers.clone());
        }
        headers.extend(request.headers.clone());
        headers
    }
}

#[async_trait]
impl Provider for JsCustomProvider {
    fn id(&self) -> ProviderId {
        self.id.clone()
    }

    fn name(&self) -> String {
        self.display_name.clone()
    }

    fn availability(&self) -> ProviderAvailability {
        if self.available.load(Ordering::Acquire) {
            ProviderAvailability::Available
        } else {
            ProviderAvailability::MissingCredentials
        }
    }

    async fn filter_available_models(
        &self,
        models: Vec<AnyModelSpec>,
        signal: AbortSignal,
    ) -> Result<Vec<AnyModelSpec>, ProviderError> {
        if signal.is_aborted() {
            return Err(ProviderError::Aborted);
        }
        if let Some(resolver) = self.credential_resolver() {
            let available = resolver.is_available(&signal).await?;
            self.set_available(available);
            return Ok(if available { models } else { Vec::new() });
        }
        if self.availability().is_available() {
            Ok(models)
        } else {
            Ok(Vec::new())
        }
    }

    async fn stream(
        &self,
        request: ProviderRequest,
        _context: ProviderCallContext,
        signal: AbortSignal,
    ) -> Result<ProviderStream, ProviderError> {
        if signal.is_aborted() {
            return Err(ProviderError::Aborted);
        }
        let api_key = self.resolve_api_key(&signal).await?;
        let model_json = self.model_json(&request);
        let headers = self.merged_headers(&request);
        let tools = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "label": tool.label,
                    "description": tool.description,
                    "parameters": tool.parameters,
                })
            })
            .collect::<Vec<_>>();
        let payload = json!({
            "model": model_json,
            "context": {
                "systemPrompt": request.system_prompt,
                "messages": request.messages,
                "tools": tools,
            },
            "options": {
                "apiKey": api_key,
                "reasoning": request.thinking_level,
                "thinkingBudgets": request.thinking_budgets,
                "maxTokens": request.max_output_tokens,
                "cacheRetention": request.cache_retention.map(cache_retention_name),
                "headers": headers,
                "sessionId": request.session_id,
            },
        });

        let invocation_id = format!(
            "js-invocation-{}",
            NEXT_JS_INVOCATION_ID.fetch_add(1, Ordering::Relaxed)
        );
        let invocation = JsInvocation {
            invocation_id: invocation_id.clone(),
            generation_id: self.lease.generation_id.clone(),
            callback_id: self.stream_callback_id.clone(),
            kind: JsInvocationKind::ProviderStream,
            payload,
        };

        let (sender, receiver) =
            mpsc::unbounded_channel::<Option<Result<StreamEvent, ProviderError>>>();
        let completed = Arc::new(AtomicBool::new(false));
        let task_lease = Arc::clone(&self.lease);
        let task_signal = signal.clone();
        let task_sender = sender.clone();
        let task_completed = Arc::clone(&completed);
        let task_invocation_id = invocation_id.clone();

        let sink_slot = Arc::new(Mutex::new(Some(sender)));
        let sink_sender = Arc::clone(&sink_slot);
        let sink: JsProviderStreamSink = Arc::new(move |item| {
            let guard = sink_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(tx) = guard.as_ref() {
                let _ = tx.send(Some(item));
            }
        });
        let task_sink_slot = Arc::clone(&sink_slot);

        let handle = tokio::spawn(async move {
            tokio::select! {
                result = task_lease.dispatcher.invoke_provider_stream(
                    invocation,
                    PluginContextEpoch::unavailable().handle(PluginContextScope::Base),
                    sink,
                ) => {
                    task_completed.store(true, Ordering::Release);
                    *task_sink_slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                    if let Err(error) = result {
                        let _ = task_sender.send(Some(Err(ProviderError::Failure(error.message))));
                    }
                    let _ = task_sender.send(None);
                }
                () = task_signal.wait() => {
                    task_completed.store(true, Ordering::Release);
                    *task_sink_slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                    task_lease.dispatcher.cancel(&task_invocation_id);
                    let _ = task_sender.send(Some(Err(ProviderError::Aborted)));
                    let _ = task_sender.send(None);
                }
            }
        });

        Ok(Box::pin(ReceiverProviderStream {
            receiver,
            guard: Some(StreamInvocationGuard {
                lease: Arc::clone(&self.lease),
                invocation_id,
                completed,
                sink_slot,
                handle,
            }),
        }))
    }
}

pub(crate) struct JsCustomProvidersPlugin {
    providers: Vec<Arc<JsCustomProvider>>,
}

impl JsCustomProvidersPlugin {
    pub(crate) fn from_registrations(
        registrations: &[JsProviderRegistration],
        lease: &Arc<JsGenerationLease>,
        resolvers: &SharedProviderResolvers,
    ) -> (Option<Arc<dyn ProviderPlugin>>, Vec<Arc<JsCustomProvider>>) {
        let mut by_id: BTreeMap<ProviderId, Arc<JsCustomProvider>> = BTreeMap::new();
        for registration in registrations {
            if let Some(provider) = JsCustomProvider::from_registration(
                registration,
                Arc::clone(lease),
                Arc::clone(resolvers),
            ) {
                by_id.insert(provider.id.clone(), provider);
            }
        }
        let providers: Vec<Arc<JsCustomProvider>> = by_id.into_values().collect();
        if providers.is_empty() {
            return (None, Vec::new());
        }
        let plugin = Arc::new(Self {
            providers: providers.clone(),
        }) as Arc<dyn ProviderPlugin>;
        (Some(plugin), providers)
    }
}

#[pi_plugin::provider_plugin]
impl ProviderPlugin for JsCustomProvidersPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("js:custom-providers")
    }

    fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
        for provider in &self.providers {
            context.register_provider_override(Arc::clone(provider) as Arc<dyn Provider>)?;
            if provider.has_models_array {
                let models = provider
                    .models
                    .iter()
                    .cloned()
                    .map(AnyModelSpec::Chat)
                    .collect();
                context.replace_provider_models_of_type(
                    provider.id.clone(),
                    ModelType::Chat,
                    models,
                )?;
            }
        }
        Ok(())
    }
}

type StreamSinkSlot =
    Arc<Mutex<Option<mpsc::UnboundedSender<Option<Result<StreamEvent, ProviderError>>>>>>;

struct StreamInvocationGuard {
    lease: Arc<JsGenerationLease>,
    invocation_id: String,
    completed: Arc<AtomicBool>,
    sink_slot: StreamSinkSlot,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for StreamInvocationGuard {
    fn drop(&mut self) {
        if !self.completed.swap(true, Ordering::AcqRel) {
            *self
                .sink_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            self.lease.dispatcher.cancel(&self.invocation_id);
            self.handle.abort();
        }
    }
}

struct ReceiverProviderStream {
    receiver: mpsc::UnboundedReceiver<Option<Result<StreamEvent, ProviderError>>>,
    guard: Option<StreamInvocationGuard>,
}

impl Stream for ReceiverProviderStream {
    type Item = Result<StreamEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.receiver.poll_recv(cx) {
            Poll::Ready(None | Some(None)) => {
                if let Some(guard) = &self.guard {
                    guard.completed.store(true, Ordering::Release);
                }
                self.guard = None;
                self.receiver.close();
                Poll::Ready(None)
            }
            Poll::Ready(Some(Some(item))) => Poll::Ready(Some(item)),
            Poll::Pending => Poll::Pending,
        }
    }
}

const fn cache_retention_name(retention: CacheRetention) -> &'static str {
    match retention {
        CacheRetention::None => "none",
        CacheRetention::Short => "short",
        CacheRetention::Long => "long",
    }
}

fn resolve_inline_api_key(configured: &str) -> Option<String> {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = std::env::var(trimmed)
        && !value.trim().is_empty()
    {
        return Some(value);
    }
    if trimmed.starts_with('!') || trimmed.contains("${") || trimmed.starts_with('$') {
        return None;
    }
    Some(trimmed.to_string())
}

fn parse_string_map(value: Option<&Value>) -> BTreeMap<String, String> {
    value
        .and_then(Value::as_object)
        .map(|object| {
            object
                .iter()
                .filter_map(|(key, entry)| {
                    entry.as_str().map(|text| (key.clone(), text.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_model_inputs(value: Option<&Value>) -> Option<Vec<ModelInput>> {
    let array = value?.as_array()?;
    let inputs: Vec<ModelInput> = array
        .iter()
        .filter_map(|item| match item.as_str() {
            Some("text") => Some(ModelInput::Text),
            Some("image") => Some(ModelInput::Image),
            _ => None,
        })
        .collect();
    (!inputs.is_empty()).then_some(inputs)
}

fn parse_model_cost(value: Option<&Value>) -> Option<ModelCost> {
    let cost = value?;
    serde_json::from_value::<ModelCost>(cost.clone()).ok()
}
