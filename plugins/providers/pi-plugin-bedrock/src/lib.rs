#![forbid(unsafe_code)]

mod catalog;
mod credentials;
mod eventstream;
mod sigv4;
mod wire;

pub use catalog::amazon_bedrock_models;
pub use credentials::AwsCredentialSettings;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use pi_core::{AbortSignal, PluginId, ProviderId};
use pi_plugin::{
    Provider, ProviderAvailability, ProviderCallContext, ProviderError, ProviderPlugin,
    ProviderRegisterContext, ProviderRequest, ProviderStream,
};
use pi_provider::{
    HttpTransport, ReqwestTransport, TransportError, insert_header, read_error_response,
};
use time::OffsetDateTime;
use url::Url;

use crate::credentials::AwsCredentialResolver;
use crate::sigv4::sign_request;
use crate::wire::{request_body_with_context, stream_response};

pub const BEDROCK_CONVERSE_STREAM_API: &str = "bedrock-converse-stream";
pub const AMAZON_BEDROCK_PROVIDER_ID: &str = "amazon-bedrock";
pub const DEFAULT_BEDROCK_BASE_URL: &str = "https://bedrock-runtime.us-east-1.amazonaws.com";

const MODEL_ID_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'!')
    .add(b'"')
    .add(b'#')
    .add(b'$')
    .add(b'%')
    .add(b'&')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'=')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

pub struct AmazonBedrockPlugin {
    provider: Arc<dyn Provider>,
}

impl AmazonBedrockPlugin {
    pub fn with_credential_source(
        mut self,
        source: Arc<dyn pi_provider::CredentialSource>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        self.provider = Arc::new(pi_provider::CredentialProvider::new(
            self.provider,
            source,
            move |credential| {
                let config = BedrockConfig::from_credential(credential)?;
                Ok(Arc::new(AmazonBedrockProvider::with_transport(
                    config,
                    Arc::clone(&transport),
                )?))
            },
        ));
        self
    }

    /// Add the local AWS default credential chain to a stored credential
    /// source without resolving credentials or starting the AWS CLI during an
    /// availability query.
    pub fn with_ambient_credential_source(
        self,
        source: Arc<dyn pi_provider::CredentialSource>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        self.with_credential_source(
            Arc::new(BedrockCredentialSource { inner: source }),
            transport,
        )
    }

    pub fn discover() -> Result<Self, ProviderError> {
        Self::from_stored(None, BTreeMap::new())
    }

    pub fn from_stored(
        bearer_token: Option<String>,
        overrides: BTreeMap<String, String>,
    ) -> Result<Self, ProviderError> {
        Self::from_stored_with_transport(bearer_token, overrides, Arc::new(ReqwestTransport::new()))
    }

    pub fn new_isolated_with_transport(
        bearer_token: Option<String>,
        values: BTreeMap<String, String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        let prefer_profile = values.contains_key("AWS_PROFILE");
        let config = BedrockConfig::from_settings(
            bearer_token,
            AwsCredentialSettings::from_values_with_defaults(values, prefer_profile, false),
        )?;
        Ok(Self {
            provider: Arc::new(AmazonBedrockProvider::with_transport(config, transport)?),
        })
    }

    pub fn from_stored_with_transport(
        bearer_token: Option<String>,
        overrides: BTreeMap<String, String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        let config = BedrockConfig::from_environment(bearer_token, overrides)?;
        Ok(Self {
            provider: Arc::new(AmazonBedrockProvider::with_transport(config, transport)?),
        })
    }
}

#[pi_plugin::provider_plugin]
impl ProviderPlugin for AmazonBedrockPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("amazon-bedrock-provider")
    }

    fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_provider(self.provider.clone())?;
        for model in amazon_bedrock_models() {
            context.register_model(model)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct BedrockConfig {
    pub provider_id: ProviderId,
    pub base_url: Option<String>,
    pub region: Option<String>,
    pub bearer_token: Option<String>,
    pub skip_auth: bool,
    pub credential_settings: AwsCredentialSettings,
    pub headers: BTreeMap<String, String>,
}

impl BedrockConfig {
    pub fn from_environment(
        bearer_token: Option<String>,
        overrides: BTreeMap<String, String>,
    ) -> Result<Self, ProviderError> {
        let credential_settings = AwsCredentialSettings::from_environment(overrides);
        Self::from_settings(bearer_token, credential_settings)
    }

    fn from_credential(
        credential: Option<&pi_provider::ProviderCredential>,
    ) -> Result<Self, ProviderError> {
        let environment = credential_environment(credential);
        let prefer_profile = credential
            .and_then(|credential| credential.metadata.get("preferProfile"))
            .and_then(|value| serde_json::from_str::<bool>(value.get()).ok())
            .unwrap_or_else(|| environment.contains_key("AWS_PROFILE"));
        let allow_default_files = credential
            .and_then(|credential| credential.metadata.get("allowDefaultFiles"))
            .and_then(|value| serde_json::from_str::<bool>(value.get()).ok())
            .unwrap_or(false);
        let bearer_token = credential
            .map(|credential| credential.secret.trim())
            .filter(|secret| !secret.is_empty())
            .map(str::to_owned);
        Self::from_settings(
            bearer_token,
            AwsCredentialSettings::from_values_with_defaults(
                environment,
                prefer_profile,
                allow_default_files,
            ),
        )
    }

    fn from_settings(
        bearer_token: Option<String>,
        credential_settings: AwsCredentialSettings,
    ) -> Result<Self, ProviderError> {
        let region = credential_settings
            .get("AWS_REGION")
            .or_else(|| credential_settings.get("AWS_DEFAULT_REGION"))
            .map(str::to_owned)
            .or(credential_settings.profile_region()?);
        let config = Self {
            provider_id: ProviderId::new(AMAZON_BEDROCK_PROVIDER_ID),
            base_url: credential_settings
                .get("AWS_BEDROCK_BASE_URL")
                .map(str::to_owned),
            region,
            bearer_token: bearer_token.or_else(|| {
                credential_settings
                    .get("AWS_BEARER_TOKEN_BEDROCK")
                    .map(str::to_owned)
            }),
            skip_auth: credential_settings.get("AWS_BEDROCK_SKIP_AUTH") == Some("1"),
            credential_settings,
            headers: BTreeMap::new(),
        };
        config.validate()?;
        Ok(config)
    }

    pub fn with_bearer_token(base_url: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            provider_id: ProviderId::new(AMAZON_BEDROCK_PROVIDER_ID),
            base_url: Some(base_url.into()),
            region: None,
            bearer_token: Some(token.into()),
            skip_auth: false,
            credential_settings: AwsCredentialSettings {
                values: BTreeMap::new(),
                prefer_profile: false,
                allow_default_files: false,
            },
            headers: BTreeMap::new(),
        }
    }

    pub fn provider_id(mut self, provider_id: impl Into<ProviderId>) -> Self {
        self.provider_id = provider_id.into();
        self
    }

    fn validate(&self) -> Result<(), ProviderError> {
        if self
            .bearer_token
            .as_deref()
            .is_some_and(|token| token.trim().is_empty() || token.contains(['\r', '\n']))
        {
            return Err(ProviderError::Failure(
                "invalid Amazon Bedrock bearer token".to_string(),
            ));
        }
        if self.region.as_deref().is_some_and(|region| {
            region.trim().is_empty()
                || region.len() > 64
                || !region
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        }) {
            return Err(ProviderError::Failure(
                "invalid Amazon Bedrock region".to_string(),
            ));
        }
        if let Some(base_url) = &self.base_url {
            validate_base_url(base_url)?;
        }
        Ok(())
    }
}

struct BedrockCredentialSource {
    inner: Arc<dyn pi_provider::CredentialSource>,
}

#[async_trait]
impl pi_provider::CredentialSource for BedrockCredentialSource {
    async fn check(
        &self,
        signal: &AbortSignal,
    ) -> Result<Option<pi_provider::ProviderCredential>, ProviderError> {
        let credential = self.inner.check(signal).await?;
        if signal.is_aborted() {
            return Err(ProviderError::Aborted);
        }
        Ok(with_ambient_bedrock_credential(credential))
    }

    async fn resolve(
        &self,
        signal: &AbortSignal,
    ) -> Result<Option<pi_provider::ProviderCredential>, ProviderError> {
        let credential = self.inner.resolve(signal).await?;
        if signal.is_aborted() {
            return Err(ProviderError::Aborted);
        }
        Ok(with_ambient_bedrock_credential(credential))
    }
}

fn with_ambient_bedrock_credential(
    credential: Option<pi_provider::ProviderCredential>,
) -> Option<pi_provider::ProviderCredential> {
    let ambient = ambient_aws_environment();
    if let Some(mut credential) = credential {
        let stored = credential_environment(Some(&credential));
        let prefer_profile = stored.contains_key("AWS_PROFILE");
        let mut environment = ambient;
        environment.extend(stored);
        credential
            .metadata
            .insert("env".to_string(), raw_json(&environment));
        credential
            .metadata
            .insert("preferProfile".to_string(), raw_json(&prefer_profile));
        credential
            .metadata
            .insert("allowDefaultFiles".to_string(), raw_json(&true));
        return Some(credential);
    }
    let settings = AwsCredentialSettings::from_values_with_defaults(ambient.clone(), false, true);
    let token = settings.get("AWS_BEARER_TOKEN_BEDROCK").map(str::to_owned);
    let ready = settings.get("AWS_BEDROCK_SKIP_AUTH") == Some("1")
        || token.is_some()
        || settings.has_source();
    ready.then(|| pi_provider::ProviderCredential {
        secret: token.unwrap_or_default(),
        kind: pi_provider::CredentialKind::ApiKey,
        metadata: BTreeMap::from([
            ("env".to_string(), raw_json(&ambient)),
            ("preferProfile".to_string(), raw_json(&false)),
            ("allowDefaultFiles".to_string(), raw_json(&true)),
        ]),
    })
}

fn credential_environment(
    credential: Option<&pi_provider::ProviderCredential>,
) -> BTreeMap<String, String> {
    credential
        .and_then(|credential| credential.metadata.get("env"))
        .and_then(|environment| serde_json::from_str(environment.get()).ok())
        .unwrap_or_default()
}

fn ambient_aws_environment() -> BTreeMap<String, String> {
    [
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_PROFILE",
        "AWS_SHARED_CREDENTIALS_FILE",
        "AWS_CONFIG_FILE",
        "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
        "AWS_WEB_IDENTITY_TOKEN_FILE",
        "AWS_ROLE_ARN",
        "AWS_REGION",
        "AWS_DEFAULT_REGION",
        "AWS_BEARER_TOKEN_BEDROCK",
        "AWS_BEDROCK_BASE_URL",
        "AWS_BEDROCK_SKIP_AUTH",
        "AWS_BEDROCK_FORCE_CACHE",
        "PI_CACHE_RETENTION",
    ]
    .into_iter()
    .filter_map(|name| env(name).map(|value| (name.to_string(), value)))
    .collect()
}

pub struct AmazonBedrockProvider {
    config: BedrockConfig,
    credentials: AwsCredentialResolver,
    transport: Arc<dyn HttpTransport>,
}

impl AmazonBedrockProvider {
    pub fn new(config: BedrockConfig) -> Result<Self, ProviderError> {
        Self::with_transport(config, Arc::new(ReqwestTransport::new()))
    }

    pub fn with_transport(
        config: BedrockConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        config.validate()?;
        Ok(Self {
            credentials: AwsCredentialResolver::new(config.credential_settings.clone()),
            config,
            transport,
        })
    }

    fn target(&self, request: &ProviderRequest) -> Result<(String, String), ProviderError> {
        let arn_region = arn_region(request.model.as_str());
        let configured_region = arn_region.as_deref().or(self.config.region.as_deref());
        let model_base = request
            .model_spec
            .as_ref()
            .and_then(|model| model.base_url.as_deref());
        let candidate = self.config.base_url.as_deref().or(model_base);
        let inferred_region = candidate.and_then(standard_endpoint_region);
        let region = configured_region
            .or(inferred_region.as_deref())
            .unwrap_or("us-east-1");
        let base = match candidate {
            Some(base) if standard_endpoint_region(base).is_none() => base.to_string(),
            Some(base) if is_fips_bedrock_endpoint(base) => {
                if inferred_region.as_deref() == Some(region) {
                    base.to_string()
                } else {
                    standard_base_url_with_fips(region, true)
                }
            }
            _ => standard_base_url_with_fips(region, false),
        };
        let base = base.replace("{region}", region);
        validate_base_url(&base)?;
        let model = utf8_percent_encode(request.model.as_str(), MODEL_ID_ENCODE_SET);
        Ok((
            format!(
                "{}/model/{model}/converse-stream",
                base.trim_end_matches('/')
            ),
            region.to_string(),
        ))
    }
}

#[async_trait]
impl Provider for AmazonBedrockProvider {
    fn id(&self) -> ProviderId {
        self.config.provider_id.clone()
    }

    fn name(&self) -> String {
        if self.config.provider_id.as_str() == AMAZON_BEDROCK_PROVIDER_ID {
            "Amazon Bedrock".to_string()
        } else {
            self.config.provider_id.to_string()
        }
    }

    fn availability(&self) -> ProviderAvailability {
        if self.config.skip_auth
            || self.config.bearer_token.is_some()
            || self.credentials.has_source()
        {
            ProviderAvailability::Available
        } else {
            ProviderAvailability::MissingCredentials
        }
    }

    async fn stream(
        &self,
        request: ProviderRequest,
        context: ProviderCallContext,
        signal: AbortSignal,
    ) -> Result<ProviderStream, ProviderError> {
        let (endpoint, region) = self.target(&request)?;
        let mut request = request;
        let mut disabled =
            pi_provider::has_exceeded_strict_tool_limits(request.session_id.as_deref());
        if disabled {
            pi_provider::disable_preferred_strict_tools(&mut request.tools);
        }
        let mut diagnostic = None;
        let response = loop {
            let force_cache = self
                .config
                .credential_settings
                .get("AWS_BEDROCK_FORCE_CACHE")
                == Some("1")
                || pi_provider::lookup_provider_env(Some(context.env()), "AWS_BEDROCK_FORCE_CACHE")
                    .as_deref()
                    == Some("1");
            let body = request_body_with_context(
                &request,
                Some(&region),
                Some(context.env()),
                force_cache,
            )?;
            let payload = wire::raw_payload_adapter::build_request(
                serde_json::to_vec(&body).map_err(|error| {
                    ProviderError::Failure(format!("failed to encode Bedrock request: {error}"))
                })?,
            )?;
            let payload = context.before_provider_request(&signal, payload).await?;
            let encoded = payload.get().as_bytes();
            let mut headers = self.config.headers.clone();
            insert_header(&mut headers, "Content-Type", "application/json");
            insert_header(
                &mut headers,
                "x-amzn-bedrock-accept",
                "application/vnd.amazon.eventstream",
            );
            for (name, value) in &request.headers {
                if !is_reserved_header(name) {
                    insert_header(&mut headers, name, value);
                }
            }
            headers = context.before_provider_headers(&signal, headers).await;
            remove_reserved_auth_headers(&mut headers);
            if !self.config.skip_auth {
                if let Some(token) = &self.config.bearer_token {
                    insert_header(&mut headers, "Authorization", format!("Bearer {token}"));
                } else {
                    let credentials = self.credentials.resolve(&signal).await?;
                    sign_request(
                        &mut headers,
                        &endpoint,
                        encoded,
                        &region,
                        &credentials,
                        OffsetDateTime::now_utc(),
                    )
                    .map_err(ProviderError::Failure)?;
                }
            }
            let response = self
                .transport
                .post_json(&endpoint, &headers, &payload, signal.clone())
                .await
                .map_err(map_transport_error)?;
            context
                .after_provider_response(
                    &signal,
                    response.status,
                    response.headers.iter().cloned().collect(),
                )
                .await;
            if (200..300).contains(&response.status) {
                break response;
            }
            let status = response.status;
            let error_type = response
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("x-amzn-errortype"))
                .map(|(_, value)| value.clone());
            let message = read_error_response(response)
                .await
                .map_err(map_transport_error)?;
            let error_body = message
                .split_once('\n')
                .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok());
            let validation = error_type
                .as_deref()
                .is_some_and(|kind| kind.split(':').next() == Some("ValidationException"))
                || error_body
                    .as_ref()
                    .and_then(|body| body["__type"].as_str().or_else(|| body["type"].as_str()))
                    .is_some_and(|kind| kind.rsplit('#').next() == Some("ValidationException"));
            let has_preferred = request
                .tools
                .iter()
                .filter(|tool| pi_provider::prefers_json_schema_sampling(tool))
                .any(|tool| {
                    body["toolConfig"]["tools"].as_array().is_some_and(|tools| {
                        tools.iter().any(|entry| {
                            entry["toolSpec"]["name"] == tool.name
                                && entry["toolSpec"]["strict"] == true
                        })
                    })
                });
            if disabled
                || !has_preferred
                || signal.is_aborted()
                || status != 400
                || !validation
                || !pi_provider::is_strict_tool_limit_error(&message)
            {
                return Err(ProviderError::Failure(message));
            }
            disabled = true;
            pi_provider::mark_strict_tool_limits_exceeded(request.session_id.as_deref());
            pi_provider::disable_preferred_strict_tools(&mut request.tools);
            let diagnostic_value = serde_json::json!({
                "type": "bedrock_strict_tools_fallback",
                "timestamp": pi_utils::time::unix_timestamp_ms(),
                "error": {"message": message},
                "details": {"reason": "strict_tool_limits_exceeded"}
            });
            diagnostic = Some(raw_json(&diagnostic_value));
        };
        if !response.content_type.as_deref().is_some_and(|value| {
            value
                .to_ascii_lowercase()
                .contains("application/vnd.amazon.eventstream")
        }) {
            return Err(ProviderError::Protocol(format!(
                "unexpected Content-Type {:?}; expected application/vnd.amazon.eventstream",
                response.content_type.as_deref().unwrap_or("<missing>")
            )));
        }
        let cost = request
            .model_spec
            .as_ref()
            .map(|model| model.cost.clone())
            .unwrap_or_default();
        Ok(pi_provider::with_provider_diagnostic(
            stream_response(
                self.config.provider_id.clone(),
                request.model,
                cost,
                response.body,
                signal,
            ),
            diagnostic,
        ))
    }
}

fn raw_json(value: &impl serde::Serialize) -> Arc<serde_json::value::RawValue> {
    pi_core::json::parse_raw_value(
        &serde_json::to_vec(value).expect("provider metadata always serializes"),
    )
    .expect("serialized provider metadata is valid JSON")
}

fn validate_base_url(base_url: &str) -> Result<(), ProviderError> {
    let base_url = base_url.replace("{region}", "us-east-1");
    let url = Url::parse(base_url.trim()).map_err(|error| {
        ProviderError::Failure(format!("invalid Amazon Bedrock base URL: {error}"))
    })?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host_str().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.username() != ""
        || url.password().is_some()
    {
        return Err(ProviderError::Failure(
            "invalid Amazon Bedrock base URL".to_string(),
        ));
    }
    Ok(())
}

fn arn_region(model: &str) -> Option<String> {
    let mut fields = model.split(':');
    let arn = fields.next()?;
    let partition = fields.next()?;
    let service = fields.next()?;
    let region = fields.next()?;
    if arn == "arn" && partition.starts_with("aws") && service == "bedrock" && !region.is_empty() {
        Some(region.to_string())
    } else {
        None
    }
}

fn standard_endpoint_region(base_url: &str) -> Option<String> {
    let url = Url::parse(base_url).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let prefix = host
        .strip_prefix("bedrock-runtime.")
        .or_else(|| host.strip_prefix("bedrock-runtime-fips."))?;
    prefix
        .strip_suffix(".amazonaws.com")
        .or_else(|| prefix.strip_suffix(".amazonaws.com.cn"))
        .map(str::to_string)
}

fn is_fips_bedrock_endpoint(base_url: &str) -> bool {
    Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(|host| host.to_ascii_lowercase()))
        .is_some_and(|host| host.starts_with("bedrock-runtime-fips."))
}

fn standard_base_url_with_fips(region: &str, fips: bool) -> String {
    let suffix = if region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else {
        "amazonaws.com"
    };
    let host_prefix = if fips {
        "bedrock-runtime-fips"
    } else {
        "bedrock-runtime"
    };
    format!("https://{host_prefix}.{region}.{suffix}")
}

fn is_reserved_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == "authorization" || name == "host" || name.starts_with("x-amz-")
}

fn remove_reserved_auth_headers(headers: &mut BTreeMap<String, String>) {
    let reserved = headers
        .keys()
        .filter(|name| is_reserved_header(name))
        .cloned()
        .collect::<Vec<_>>();
    for name in reserved {
        headers.remove(&name);
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn map_transport_error(error: TransportError) -> ProviderError {
    error.into_provider_error()
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use crc32fast::hash;
    use futures::{StreamExt, stream};
    use pi_core::{AbortHandle, AnyModelSpec, ModelId, ThinkingLevel};
    use pi_provider::{CredentialKind, CredentialSource, HttpResponse, ProviderCredential};
    use serde_json::{Value, json};

    use super::*;

    #[derive(Default)]
    struct RotatingSource {
        value: Mutex<Option<ProviderCredential>>,
        checks: AtomicUsize,
        resolves: AtomicUsize,
    }

    #[async_trait]
    impl CredentialSource for RotatingSource {
        async fn check(
            &self,
            _: &AbortSignal,
        ) -> Result<Option<ProviderCredential>, ProviderError> {
            self.checks.fetch_add(1, Ordering::SeqCst);
            Ok(self.value.lock().unwrap().clone())
        }

        async fn resolve(
            &self,
            _: &AbortSignal,
        ) -> Result<Option<ProviderCredential>, ProviderError> {
            self.resolves.fetch_add(1, Ordering::SeqCst);
            Ok(self.value.lock().unwrap().clone())
        }
    }

    #[derive(Default)]
    struct NoRequestTransport(AtomicUsize);

    #[async_trait]
    impl HttpTransport for NoRequestTransport {
        async fn post_json(
            &self,
            _: &str,
            _: &BTreeMap<String, String>,
            _: &std::sync::Arc<serde_json::value::RawValue>,
            _: AbortSignal,
        ) -> Result<HttpResponse, TransportError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(TransportError::Request("unexpected request".into()))
        }
    }

    #[derive(Default)]
    struct Capture {
        url: String,
        headers: BTreeMap<String, String>,
        body: Value,
    }

    struct CapturingTransport(Arc<Mutex<Capture>>);

    #[async_trait]
    impl HttpTransport for CapturingTransport {
        async fn post_json(
            &self,
            url: &str,
            headers: &BTreeMap<String, String>,
            body: &std::sync::Arc<serde_json::value::RawValue>,
            _signal: AbortSignal,
        ) -> Result<HttpResponse, TransportError> {
            *self.0.lock().unwrap() = Capture {
                url: url.to_string(),
                headers: headers.clone(),
                body: serde_json::from_slice(body.get().as_bytes()).unwrap(),
            };
            let frames = [
                event_frame("messageStart", json!({"role":"assistant"})),
                event_frame(
                    "contentBlockDelta",
                    json!({
                        "contentBlockIndex": 0,
                        "delta": {"text": "ok"}
                    }),
                ),
                event_frame("contentBlockStop", json!({"contentBlockIndex":0})),
                event_frame("messageStop", json!({"stopReason":"end_turn"})),
                event_frame(
                    "metadata",
                    json!({
                        "usage": {"inputTokens":2,"outputTokens":1,"totalTokens":3}
                    }),
                ),
            ]
            .concat();
            Ok(HttpResponse {
                status: 200,
                content_type: Some("application/vnd.amazon.eventstream".to_string()),
                headers: Vec::new(),
                body: Box::pin(stream::iter([Ok(frames)])),
            })
        }
    }

    struct StrictLimitTransport(Mutex<Vec<Value>>);
    #[async_trait]
    impl HttpTransport for StrictLimitTransport {
        async fn post_json(
            &self,
            _: &str,
            _: &BTreeMap<String, String>,
            body: &std::sync::Arc<serde_json::value::RawValue>,
            _: AbortSignal,
        ) -> Result<HttpResponse, TransportError> {
            let mut requests = self.0.lock().unwrap();
            requests.push(serde_json::from_slice(body.get().as_bytes()).unwrap());
            let rejected = requests.len() == 1;
            let body = if rejected {
                json!({"message":"The compiled grammar is too large"})
                    .to_string()
                    .into_bytes()
            } else {
                Vec::new()
            };
            Ok(HttpResponse {
                status: if rejected { 400 } else { 200 },
                headers: vec![("x-amzn-errortype".into(), "ValidationException".into())],
                content_type: Some(
                    if rejected {
                        "application/json"
                    } else {
                        "application/vnd.amazon.eventstream"
                    }
                    .into(),
                ),
                body: Box::pin(stream::iter([Ok(body)])),
            })
        }
    }

    #[tokio::test]
    async fn availability_rechecks_aws_credentials_without_running_the_chain() {
        let source = Arc::new(RotatingSource::default());
        let transport = Arc::new(NoRequestTransport::default());
        let initial = BedrockConfig::from_settings(
            None,
            AwsCredentialSettings::from_values(BTreeMap::new(), false),
        )
        .unwrap();
        let plugin = AmazonBedrockPlugin {
            provider: Arc::new(
                AmazonBedrockProvider::with_transport(initial, transport.clone()).unwrap(),
            ),
        }
        .with_credential_source(source.clone(), transport.clone());
        let models = vec![AnyModelSpec::Chat(amazon_bedrock_models().remove(0))];
        let present = ProviderCredential {
            secret: String::new(),
            kind: CredentialKind::ApiKey,
            metadata: BTreeMap::from([(
                "env".into(),
                raw_json(&serde_json::json!({
                    "AWS_ACCESS_KEY_ID": "access",
                    "AWS_SECRET_ACCESS_KEY": "secret",
                    "AWS_REGION": "us-east-1",
                })),
            )]),
        };

        for (credential, expected) in [(None, 0), (Some(present), 1), (None, 0)] {
            *source.value.lock().unwrap() = credential;
            let (_, signal) = AbortHandle::new();
            assert_eq!(
                plugin
                    .provider
                    .filter_available_models(models.clone(), signal)
                    .await
                    .unwrap()
                    .len(),
                expected
            );
        }

        assert_eq!(source.checks.load(Ordering::SeqCst), 3);
        assert_eq!(source.resolves.load(Ordering::SeqCst), 0);
        assert_eq!(transport.0.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn strict_limit_retry_rebuilds_payload_and_keeps_required_tools_strict() {
        use pi_core::ToolSchemaStrict::{Prefer, Require};
        let transport = Arc::new(StrictLimitTransport(Mutex::new(vec![])));
        let provider = AmazonBedrockProvider::with_transport(
            BedrockConfig::with_bearer_token(DEFAULT_BEDROCK_BASE_URL, "fixture"),
            transport.clone(),
        )
        .unwrap();
        let mut request = empty_request("us.anthropic.claude-sonnet-4-6");
        request.model_spec.as_mut().unwrap().compat =
            Some(raw_json(&json!({"supportsStrictMode":true})));
        request.tools = [Prefer, Require]
            .into_iter()
            .enumerate()
            .map(|(index, strict)| pi_core::ToolSpec {
                name: format!("tool_{index}"),
                label: String::new(),
                description: String::new(),
                parameters: raw_json(
                    &json!({"type":"object","properties":{"optional":{"type":"string"}}}),
                ),
                output_schema: None,
                constrained_sampling: Some(pi_core::ConstrainedSampling::JsonSchema { strict }),
                execution_mode: pi_core::ToolExecutionMode::Parallel,
                prompt_snippet: None,
                prompt_guidelines: vec![],
            })
            .collect();
        let (_, signal) = AbortHandle::new();
        let context = ProviderCallContext::without_plugins(
            AMAZON_BEDROCK_PROVIDER_ID.into(),
            request.model.clone(),
        );
        let mut stream = provider.stream(request, context, signal).await.unwrap();
        let pi_core::StreamEvent::Start { metadata } = stream.next().await.unwrap().unwrap() else {
            panic!("missing start")
        };
        let diagnostics = metadata.diagnostics.unwrap();
        let diagnostic: Value = serde_json::from_str(diagnostics[0].get()).unwrap();
        assert_eq!(diagnostic["type"], "bedrock_strict_tools_fallback");
        let bodies = transport.0.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert_eq!(
            bodies[0]["toolConfig"]["tools"][0]["toolSpec"]["strict"],
            true
        );
        assert!(
            bodies[1]["toolConfig"]["tools"][0]["toolSpec"]
                .get("strict")
                .is_none()
        );
        assert_eq!(
            bodies[1]["toolConfig"]["tools"][1]["toolSpec"]["strict"],
            true
        );
    }

    #[tokio::test]
    async fn bearer_mode_sends_converse_request_and_decodes_eventstream() {
        let capture = Arc::new(Mutex::new(Capture::default()));
        let provider = AmazonBedrockProvider::with_transport(
            BedrockConfig::with_bearer_token(DEFAULT_BEDROCK_BASE_URL, "bedrock-token"),
            Arc::new(CapturingTransport(Arc::clone(&capture))),
        )
        .unwrap();
        let model = amazon_bedrock_models()
            .into_iter()
            .find(|model| model.id.as_str() == "us.anthropic.claude-sonnet-4-6")
            .unwrap();
        let request = ProviderRequest {
            model: ModelId::new("us.anthropic.claude-sonnet-4-6"),
            model_spec: Some(model),
            system_prompt: "system".to_string(),
            messages: Vec::new(),
            tools: Vec::new(),
            thinking_level: ThinkingLevel::Off,
            thinking_budgets: None,
            max_output_tokens: Some(100),
            cache_retention: None,
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: None,
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        };
        let (_, signal) = AbortHandle::new();
        let events = provider
            .stream(
                request,
                ProviderCallContext::without_plugins(
                    ProviderId::new(AMAZON_BEDROCK_PROVIDER_ID),
                    ModelId::new("us.anthropic.claude-sonnet-4-6"),
                ),
                signal,
            )
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");
        assert!(events.iter().any(|event| matches!(event, Ok(pi_core::StreamEvent::TextDelta { delta, .. }) if delta == "ok")));
        let capture = capture.lock().unwrap();
        assert!(
            capture
                .url
                .ends_with("/model/us.anthropic.claude-sonnet-4-6/converse-stream")
        );
        assert_eq!(capture.headers["Authorization"], "Bearer bedrock-token");
        assert_eq!(capture.body["messages"], json!([]));
    }

    #[test]
    fn target_uses_arn_region_and_encodes_model_path() {
        let provider = AmazonBedrockProvider::new(BedrockConfig::with_bearer_token(
            DEFAULT_BEDROCK_BASE_URL,
            "token",
        ))
        .unwrap();
        let mut request = empty_request("arn:aws:bedrock:eu-west-1:123:inference-profile/example");
        request.model_spec.as_mut().unwrap().base_url = None;
        let (url, region) = provider.target(&request).unwrap();
        assert_eq!(region, "eu-west-1");
        assert!(url.starts_with("https://bedrock-runtime.eu-west-1.amazonaws.com/model/"));
        assert!(
            url.contains("arn%3Aaws%3Abedrock%3Aeu-west-1%3A123%3Ainference-profile%2Fexample")
        );
    }

    fn empty_request(model: &str) -> ProviderRequest {
        ProviderRequest {
            model: ModelId::new(model),
            model_spec: Some(pi_core::ModelSpec::new(
                AMAZON_BEDROCK_PROVIDER_ID,
                model,
                model,
                BEDROCK_CONVERSE_STREAM_API,
            )),
            system_prompt: String::new(),
            messages: Vec::new(),
            tools: Vec::new(),
            thinking_level: ThinkingLevel::Off,
            thinking_budgets: None,
            max_output_tokens: None,
            cache_retention: None,
            headers: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            session_id: None,
            service_tier: None,
            thinking_display: None,
            metadata_user_id: None,
        }
    }

    fn event_frame(event_type: &str, payload: Value) -> Vec<u8> {
        let payload = serde_json::to_vec(&payload).unwrap();
        let mut headers = Vec::new();
        for (name, value) in [
            (":message-type", "event"),
            (":event-type", event_type),
            (":content-type", "application/json"),
        ] {
            headers.push(name.len() as u8);
            headers.extend_from_slice(name.as_bytes());
            headers.push(7);
            headers.extend_from_slice(&(value.len() as u16).to_be_bytes());
            headers.extend_from_slice(value.as_bytes());
        }
        let total_len = 12 + headers.len() + payload.len() + 4;
        let mut frame = Vec::new();
        frame.extend_from_slice(&(total_len as u32).to_be_bytes());
        frame.extend_from_slice(&(headers.len() as u32).to_be_bytes());
        frame.extend_from_slice(&hash(&frame).to_be_bytes());
        frame.extend_from_slice(&headers);
        frame.extend_from_slice(&payload);
        frame.extend_from_slice(&hash(&frame).to_be_bytes());
        frame
    }
}
