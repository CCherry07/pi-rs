//! Specialized HTTP model protocols. Routing and credentials remain provider-owned.
mod decisions;
mod images;
mod llama;
mod pi_native;
mod system_one;

use std::collections::BTreeMap;

use pi_core::{
    AbortSignal, ClassifierContext, ClassifierModelSpec, ClassifierOptions, ClassifierResult,
    ImageModelSpec, ImagesContext, ImagesOptions, ImagesResult, ModelCallStopReason, ModelCost,
    Usage,
};
use pi_plugin::{ProviderCallContext, ProviderError};
use pi_provider::{
    HttpTransport, TransportRetryOverride, collect_body_limited, insert_header,
    post_json_with_provider_hooks_and_retry_override, read_error_response,
};
use serde_json::Value;

mod raw_payload_adapter {
    use std::sync::Arc;

    use pi_core::json::parse_raw_value;
    use pi_plugin::ProviderError;
    use serde_json::value::RawValue;

    pub(super) fn admit(encoded: Vec<u8>) -> Result<Arc<RawValue>, ProviderError> {
        parse_raw_value(&encoded).map_err(|error| ProviderError::Protocol(error.to_string()))
    }
}

pub(super) struct OperationHttpError {
    pub status: Option<u16>,
    pub error: ProviderError,
}

impl From<ProviderError> for OperationHttpError {
    fn from(error: ProviderError) -> Self {
        Self {
            status: None,
            error,
        }
    }
}

pub(crate) struct OperationClient<'a> {
    pub transport: &'a dyn HttpTransport,
    pub context: &'a ProviderCallContext,
    pub headers: BTreeMap<String, String>,
    pub provider_env: BTreeMap<String, String>,
    pub signal: AbortSignal,
}

impl OperationClient<'_> {
    fn base_url(&self, base: &str) -> Result<String, ProviderError> {
        let mut base = base.trim_end_matches('/').to_owned();
        for name in ["CLOUDFLARE_ACCOUNT_ID", "CLOUDFLARE_GATEWAY_ID"] {
            let placeholder = format!("{{{name}}}");
            if base.contains(&placeholder) {
                let value = self
                    .provider_env
                    .get(name)
                    .cloned()
                    .or_else(|| std::env::var(name).ok())
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| invalid(format!("missing {name}")))?;
                // Preserve path-segment identity instead of accepting an injected route.
                let mut url =
                    url::Url::parse("https://routing.invalid/").expect("valid static URL");
                url.path_segments_mut().expect("HTTP URL").push(&value);
                base = base.replace(&placeholder, url.path().trim_start_matches('/'));
            }
        }
        Ok(base)
    }

    async fn post(
        &self,
        url: String,
        payload: Value,
        observe: bool,
    ) -> Result<Value, ProviderError> {
        self.post_with_retry(url, payload, observe, TransportRetryOverride::default())
            .await
            .map_err(|err| err.error)
    }

    async fn post_with_retry(
        &self,
        url: String,
        payload: Value,
        observe: bool,
        retry_override: TransportRetryOverride<'_>,
    ) -> Result<Value, OperationHttpError> {
        let result = async {
            let payload =
                raw_payload_adapter::admit(serde_json::to_vec(&payload).map_err(|error| {
                    ProviderError::Failure(format!(
                        "failed to encode model operation request: {error}"
                    ))
                })?)?;
            let payload = if observe {
                self.context
                    .before_provider_request(&self.signal, payload)
                    .await?
            } else {
                payload
            };
            let response = if observe {
                post_json_with_provider_hooks_and_retry_override(
                    self.transport,
                    self.context,
                    &url,
                    self.headers.clone(),
                    &payload,
                    retry_override,
                    self.signal.clone(),
                )
                .await
            } else {
                self.transport
                    .post_json_with_retry_override(
                        &url,
                        &self.headers,
                        &payload,
                        retry_override,
                        self.signal.clone(),
                    )
                    .await
            }
            .map_err(|error| error.into_provider_error())?;
            let status = response.status;
            if !(200..300).contains(&status) {
                let message = read_error_response(response)
                    .await
                    .map_err(|e| e.into_provider_error())?;
                return Err(OperationHttpError {
                    status: Some(status),
                    error: ProviderError::Failure(message),
                });
            }
            let body = collect_body_limited(response.body, 32 * 1024 * 1024)
                .await
                .map_err(|e| e.into_provider_error())?;
            serde_json::from_str(&body)
                .map_err(|e| ProviderError::Protocol(format!("invalid model response: {e}")).into())
        };
        tokio::select! {
            biased;
            _ = self.signal.wait() => Err(ProviderError::Aborted.into()),
            result = result => result,
        }
    }
}

pub(crate) async fn classify(
    model: ClassifierModelSpec,
    input: ClassifierContext,
    options: ClassifierOptions,
    mut client: OperationClient<'_>,
) -> ClassifierResult {
    let mut output = ClassifierResult {
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        answers: Default::default(),
        response_id: None,
        usage: None,
        stop_reason: ModelCallStopReason::Stop,
        error_message: None,
        timestamp_ms: now_ms(),
    };
    let call = async {
        let base = client.base_url(
            model
                .base_url
                .as_deref()
                .ok_or_else(|| invalid("classifier model requires baseUrl"))?,
        )?;
        if model.api == "llama-cpp-classify" {
            return llama::classify(&model, &input, |url, payload, observe| {
                Box::pin(client.post(url, payload, observe))
            })
            .await;
        }
        if model.api == "pi-decision" {
            let payload = pi_native::decision_payload(&model, &input, &options)?;
            let response = client.post(format!("{base}/decision"), payload, true).await?;
            // Billed usage and responseId survive answer validation errors.
            output.response_id = response
                .get("responseId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            output.usage = pi_native::parse_pi_usage(response.get("usage"), &model.cost);
            return pi_native::parse_decision_response(&response, &input);
        }
        let (url, payload, retry_override) = match model.api.as_str() {
            "typesafe-system-one" | "cloudflare-workers-ai-system-one" => {
                let (payload, opt_in) = system_one::payload(&model, &input)?;
                if opt_in
                    && !client
                        .headers
                        .keys()
                        .any(|key| key.eq_ignore_ascii_case("TypeSafe-Danger-Zone-Images"))
                {
                    insert_header(&mut client.headers, "TypeSafe-Danger-Zone-Images", "true");
                }
                let endpoint = if model.api == "typesafe-system-one" {
                    "systemone"
                } else {
                    "run"
                };
                (
                    format!("{base}/{endpoint}"),
                    payload,
                    TransportRetryOverride::default(),
                )
            }
            "openai-decisions" => (
                format!("{base}/decisions"),
                decisions::payload(model.id.as_str(), &input)?,
                TransportRetryOverride {
                    max_retries: None,
                    no_retry_statuses: &[504],
                },
            ),
            api => return Err(invalid(format!("unsupported classifier API: {api}"))),
        };
        let response = client
            .post_with_retry(url, payload, true, retry_override)
            .await
            .map_err(|err| {
                if model.api == "openai-decisions" && err.status == Some(504) {
                    ProviderError::Failure(
                        "OpenAI Decisions API error (504): the request timed out at the gateway. Very large inputs (above roughly 600K tokens) currently exceed its time limit.".into(),
                    )
                } else {
                    err.error
                }
            })?;
        let body = if model.api == "cloudflare-workers-ai-system-one" {
            system_one::cloudflare_output(&response)?
        } else {
            &response
        };
        if model.api != "openai-decisions" {
            output.response_id = body
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
        }
        // Billed usage survives malformed answers, as it does in Pi.
        let mut usage = classifier_usage(body.get("usage"), &model.cost);
        if let Some(usage_ref) = &mut usage
            && model.api == "typesafe-system-one"
            && is_openrouter_model(model.provider.as_str(), &base)
        {
            images::apply_openrouter_reported_cost(usage_ref, body.get("usage"), false);
        }
        output.usage = usage;
        if model.api == "openai-decisions" {
            decisions::answers(body, &input)
        } else {
            system_one::answers(body, &input)
        }
    }
    .await;
    match call {
        Ok(answers) => output.answers = answers,
        Err(error) => {
            output.stop_reason = if client.signal.is_aborted() {
                ModelCallStopReason::Aborted
            } else {
                ModelCallStopReason::Error
            };
            output.error_message = Some(error.to_string());
        }
    }
    output
}

pub(crate) async fn generate_images(
    model: ImageModelSpec,
    input: ImagesContext,
    options: ImagesOptions,
    client: OperationClient<'_>,
) -> ImagesResult {
    let mut output = ImagesResult {
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        output: vec![],
        response_id: None,
        usage: None,
        stop_reason: ModelCallStopReason::Stop,
        error_message: None,
        timestamp_ms: now_ms(),
    };
    let call = async {
        let base = client.base_url(
            model
                .base_url
                .as_deref()
                .ok_or_else(|| invalid("image model requires baseUrl"))?,
        )?;
        match model.api.as_str() {
            "openrouter-chat-images" => {
                // Image generation is billed per completed image, so default to no automatic retries.
                let no_retry = TransportRetryOverride {
                    max_retries: Some(0),
                    no_retry_statuses: &[],
                };
                let response = client
                    .post_with_retry(
                        format!("{base}/chat/completions"),
                        images::chat_payload(&model, &input, &options),
                        true,
                        no_retry,
                    )
                    .await
                    .map_err(|err| err.error)?;
                let parsed = images::parse_chat_response(&response, &model.cost);
                output.response_id = parsed.response_id;
                output.usage = parsed.usage;
                if let Some(error_message) = parsed.error_message {
                    output.stop_reason = ModelCallStopReason::Error;
                    output.error_message = Some(error_message);
                } else {
                    output.output = parsed.output;
                }
            }
            "openrouter-images" => {
                let payload = images::endpoint_payload(&model, &input, &options)?;
                let no_retry = TransportRetryOverride {
                    max_retries: Some(0),
                    no_retry_statuses: &[],
                };
                let response = client
                    .post_with_retry(format!("{base}/images"), payload, true, no_retry)
                    .await
                    .map_err(|err| err.error)?;
                let parsed = images::parse_endpoint_response(&response, &model.cost);
                output.response_id = parsed.response_id;
                output.usage = parsed.usage;
                if let Some(error_message) = parsed.error_message {
                    output.stop_reason = ModelCallStopReason::Error;
                    output.error_message = Some(error_message);
                } else {
                    output.output = parsed.output;
                }
            }
            "pi-image" => {
                let payload = pi_native::image_payload(&model, &input, &options)?;
                let response = client.post(format!("{base}/image"), payload, true).await?;
                output.response_id = response
                    .get("responseId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                output.usage = pi_native::parse_pi_usage(response.get("usage"), &model.cost);
                output.output = pi_native::parse_image_response(&response)?;
            }
            api => return Err(invalid(format!("unsupported image API: {api}"))),
        }
        Ok::<_, ProviderError>(())
    }
    .await;
    if let Err(error) = call {
        output.output.clear();
        output.stop_reason = if client.signal.is_aborted() {
            ModelCallStopReason::Aborted
        } else {
            ModelCallStopReason::Error
        };
        output.error_message = Some(error.to_string());
    }
    output
}

fn is_openrouter_model(provider: &str, base_url: &str) -> bool {
    provider == "openrouter" || base_url.contains("openrouter.ai")
}

fn classifier_usage(value: Option<&Value>, cost: &ModelCost) -> Option<Usage> {
    let value = value?.as_object()?;
    if !value.contains_key("input_tokens") && !value.contains_key("output_tokens") {
        return None;
    }
    let total_input = count(value.get("input_tokens"));
    let output = count(value.get("output_tokens"));
    let details = value.get("input_tokens_details");
    let cache_read = count(details.and_then(|d| d.get("cached_tokens"))).min(total_input);
    let cache_write =
        count(details.and_then(|d| d.get("cache_write_tokens"))).min(total_input - cache_read);
    let input = total_input - cache_read - cache_write;
    let mut usage = Usage {
        input,
        output,
        cache_read,
        cache_write,
        total_tokens: total_input.saturating_add(output),
        ..Usage::default()
    };
    usage.cost = cost.calculate(&usage);
    Some(usage)
}
fn count(value: Option<&Value>) -> u64 {
    if let Some(n) = value.and_then(Value::as_u64) {
        return n;
    }
    value
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n > 0.0)
        .map_or(0, |n| n as u64)
}
fn invalid(message: impl Into<String>) -> ProviderError {
    ProviderError::Protocol(message.into())
}
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[cfg(test)]
mod tests;
