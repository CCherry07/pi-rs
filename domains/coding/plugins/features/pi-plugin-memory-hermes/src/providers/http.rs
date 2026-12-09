//! HTTP/JSON adapter implementing [`ExternalMemoryProvider`] with request-time
//! `apiKeyEnv` expansion (never persisted or cached).

use std::collections::BTreeMap;

use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use serde_json::{Value, json};

use super::port::{
    ExternalMemoryProvider, ExternalToolSpec, PreCompressPayload, PrefetchInput, ProviderError,
    ProviderInitContext, SessionEndPayload, TurnSyncPayload,
};
use crate::config::ExternalProviderConfig;

#[derive(Debug, Deserialize)]
struct ContentResponse {
    #[serde(default)]
    content: Option<String>,
}

/// Production HTTP adapter for remote/local external memory services.
pub(crate) struct HttpMemoryProvider {
    id: String,
    base_url: String,
    api_key_env: Option<String>,
    headers: BTreeMap<String, String>,
    tools: Vec<ExternalToolSpec>,
    client: reqwest::Client,
}

impl HttpMemoryProvider {
    pub(crate) fn from_config(config: &ExternalProviderConfig) -> Result<Self, ProviderError> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            .build()
            .map_err(|error| ProviderError::Unavailable(error.to_string()))?;
        let tools = config
            .tools
            .iter()
            .map(|tool| ExternalToolSpec {
                name: tool.name.clone(),
                label: tool.label.clone(),
                description: tool.description.clone(),
                parameters: tool.parameters.clone(),
            })
            .collect();
        Ok(Self {
            id: config.id.clone(),
            base_url: config.base_url.trim_end_matches('/').to_string(),
            api_key_env: config.api_key_env.clone(),
            headers: config.headers.clone(),
            tools,
            client,
        })
    }

    fn endpoint(&self, suffix: &str) -> String {
        format!("{}{suffix}", self.base_url)
    }

    /// Expands `apiKeyEnv` strictly at request time so secrets never live in
    /// config snapshots, struct fields, or logs.
    fn request_headers(&self) -> Result<HeaderMap, ProviderError> {
        let mut map = HeaderMap::new();
        for (name, value) in &self.headers {
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
                ProviderError::Unavailable(format!("invalid header name '{name}': {error}"))
            })?;
            let header_value = HeaderValue::from_str(value).map_err(|error| {
                ProviderError::Unavailable(format!("invalid header value for '{name}': {error}"))
            })?;
            map.insert(header_name, header_value);
        }
        if let Some(env_name) = self.api_key_env.as_deref()
            && let Ok(secret) = std::env::var(env_name)
            && !secret.trim().is_empty()
        {
            let bearer = format!("Bearer {}", secret.trim());
            let header_value = HeaderValue::from_str(&bearer).map_err(|error| {
                ProviderError::Unavailable(format!(
                    "invalid bearer token from env '{env_name}': {error}"
                ))
            })?;
            map.insert(AUTHORIZATION, header_value);
        }
        Ok(map)
    }

    async fn post_empty<T: serde::Serialize>(
        &self,
        suffix: &str,
        body: &T,
    ) -> Result<(), ProviderError> {
        let headers = self.request_headers()?;
        let response = self
            .client
            .post(self.endpoint(suffix))
            .headers(headers)
            .json(body)
            .send()
            .await
            .map_err(|error| ProviderError::Transport(error.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ProviderError::Transport(format!(
                "POST {suffix} failed with HTTP {}",
                status.as_u16()
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl ExternalMemoryProvider for HttpMemoryProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn tool_specs(&self) -> Vec<ExternalToolSpec> {
        self.tools.clone()
    }

    async fn initialize(&self, ctx: &ProviderInitContext) -> Result<(), ProviderError> {
        self.post_empty("/v1/initialize", ctx).await
    }

    async fn system_prompt_block(&self) -> Result<Option<String>, ProviderError> {
        let headers = self.request_headers()?;
        let response = self
            .client
            .get(self.endpoint("/v1/system-prompt"))
            .headers(headers)
            .send()
            .await
            .map_err(|error| ProviderError::Transport(error.to_string()))?;
        let status = response.status();
        if status.as_u16() == 404 || status.as_u16() == 204 {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(ProviderError::Transport(format!(
                "GET /v1/system-prompt failed with HTTP {}",
                status.as_u16()
            )));
        }
        let parsed: ContentResponse = response
            .json()
            .await
            .map_err(|error| ProviderError::InvalidResponse(error.to_string()))?;
        Ok(parsed
            .content
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty()))
    }

    async fn prefetch(&self, input: &PrefetchInput) -> Result<Option<String>, ProviderError> {
        let headers = self.request_headers()?;
        let response = self
            .client
            .post(self.endpoint("/v1/prefetch"))
            .headers(headers)
            .json(input)
            .send()
            .await
            .map_err(|error| ProviderError::Transport(error.to_string()))?;
        let status = response.status();
        if status.as_u16() == 204 {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(ProviderError::Transport(format!(
                "POST /v1/prefetch failed with HTTP {}",
                status.as_u16()
            )));
        }
        let parsed: ContentResponse = response
            .json()
            .await
            .map_err(|error| ProviderError::InvalidResponse(error.to_string()))?;
        Ok(parsed
            .content
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty()))
    }

    async fn sync_turn(&self, payload: &TurnSyncPayload) -> Result<(), ProviderError> {
        self.post_empty("/v1/sync-turn", payload).await
    }

    async fn on_pre_compress(&self, payload: &PreCompressPayload) -> Result<(), ProviderError> {
        self.post_empty("/v1/pre-compress", payload).await
    }

    async fn on_session_end(&self, payload: &SessionEndPayload) -> Result<(), ProviderError> {
        self.post_empty("/v1/session-end", payload).await
    }

    async fn call_tool(&self, name: &str, args: Value) -> Result<Value, ProviderError> {
        if !self.tools.iter().any(|tool| tool.name == name) {
            return Err(ProviderError::ToolNotFound(name.to_string()));
        }
        let encoded_name = crate::tools::percent_encode(name);
        let suffix = format!("/v1/tools/{encoded_name}");
        let headers = self.request_headers()?;
        let response = self
            .client
            .post(self.endpoint(&suffix))
            .headers(headers)
            .json(&json!({ "arguments": args }))
            .send()
            .await
            .map_err(|error| ProviderError::Transport(error.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ProviderError::Transport(format!(
                "POST {suffix} failed with HTTP {}",
                status.as_u16()
            )));
        }
        response
            .json::<Value>()
            .await
            .map_err(|error| ProviderError::InvalidResponse(error.to_string()))
    }

    async fn shutdown(&self) -> Result<(), ProviderError> {
        self.post_empty("/v1/shutdown", &json!({})).await
    }
}
