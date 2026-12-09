//! Radius gateway provider (`pi-messages`), persisted dynamic catalog (`models-store.json`),
//! and browser/device-code OAuth client.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use pi_core::{
    AnyModelSpec, ClassifierModelSpec, ImageModelSpec, ModelCost, ModelInput, ModelSpec, PluginId,
    ProviderId,
};
use pi_plugin::{Provider, ProviderError, ProviderPlugin, ProviderRegisterContext};
use pi_provider::pi_messages::{PI_MESSAGES_API, PiMessagesConfig, PiMessagesProvider};
use pi_provider::{CredentialProvider, CredentialSource, HttpTransport, ReqwestTransport};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const RADIUS_PROVIDER_ID: &str = "radius";
pub const DEFAULT_RADIUS_GATEWAY: &str = "https://radius.pi.dev";
pub const ENV_RADIUS_GATEWAY: &str = "PI_RADIUS_GATEWAY";
pub const RADIUS_CALLBACK_HOST: &str = "127.0.0.1";
pub const RADIUS_CALLBACK_PORT: u16 = 1456;
pub const RADIUS_CALLBACK_PATH: &str = "/oauth/callback";
pub const RADIUS_REDIRECT_URI: &str = "http://127.0.0.1:1456/oauth/callback";

pub fn normalize_radius_gateway_url(value: &str) -> String {
    let trimmed = value.trim();
    let with_scheme = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://")
        || trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://")
    {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    with_scheme.trim_end_matches('/').to_owned()
}

pub fn gateway_from_base_url(base_url: &str) -> String {
    let normalized = normalize_radius_gateway_url(base_url);
    normalized
        .strip_suffix("/v1")
        .unwrap_or(&normalized)
        .trim_end_matches('/')
        .to_owned()
}

pub fn radius_gateway_url() -> String {
    std::env::var(ENV_RADIUS_GATEWAY)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map_or_else(
            || DEFAULT_RADIUS_GATEWAY.to_owned(),
            |value| normalize_radius_gateway_url(&value),
        )
}

fn baseline_catalog() -> &'static [ModelSpec] {
    static BASELINE: OnceLock<Vec<ModelSpec>> = OnceLock::new();
    BASELINE.get_or_init(|| {
        serde_json::from_str(include_str!("data/radius.json")).expect("checked-in Radius catalog")
    })
}

pub fn radius_baseline_models_for(provider_id: &str, gateway: &str) -> Vec<ModelSpec> {
    if normalize_radius_gateway_url(gateway) != DEFAULT_RADIUS_GATEWAY {
        return Vec::new();
    }
    baseline_catalog()
        .iter()
        .cloned()
        .map(|mut model| {
            model.provider = ProviderId::new(provider_id);
            model
        })
        .collect()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ModelsStoreEntry {
    models: Vec<Value>,
    checked_at: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RadiusGatewayConfig {
    pub base_url: String,
    pub models: Vec<Value>,
    #[serde(default)]
    pub decision: Vec<Value>,
    #[serde(default)]
    pub images: Vec<Value>,
}

fn parse_gateway_chat_model(provider_id: &str, base_url: &str, raw: &Value) -> Option<ModelSpec> {
    let object = raw.as_object()?;
    let id = object.get("id")?.as_str()?;
    let name = object.get("name")?.as_str()?;
    let reasoning = object.get("reasoning")?.as_bool()?;
    let context_window = object.get("contextWindow")?.as_u64()?;
    let max_tokens = object.get("maxTokens")?.as_u64()?;
    let input_array = object.get("input")?.as_array()?;
    let cost: ModelCost = serde_json::from_value(object.get("cost")?.clone()).ok()?;
    let input = input_array
        .iter()
        .filter_map(|item| match item.as_str() {
            Some("text") => Some(ModelInput::Text),
            Some("image") => Some(ModelInput::Image),
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut spec = ModelSpec::new(provider_id, id, name, PI_MESSAGES_API);
    spec.base_url = Some(base_url.to_owned());
    spec.reasoning = reasoning;
    spec.input = input;
    spec.cost = cost;
    spec.context_window = context_window;
    spec.max_tokens = max_tokens;
    if let Some(map) = object.get("thinkingLevelMap")
        && let Ok(parsed) = serde_json::from_value(map.clone())
    {
        spec.thinking_level_map = parsed;
    }
    if let Some(limits) = object.get("inputLimits")
        && let Ok(parsed) = serde_json::from_value(limits.clone())
    {
        spec.input_limits = Some(parsed);
    }
    if let Some(cache) = object.get("promptCache")
        && let Ok(parsed) = serde_json::from_value(cache.clone())
    {
        spec.prompt_cache = Some(Box::new(parsed));
    }
    Some(spec)
}

fn parse_modalities(values: &[Value]) -> Vec<ModelInput> {
    values
        .iter()
        .filter_map(|item| match item.as_str() {
            Some("text") => Some(ModelInput::Text),
            Some("image") => Some(ModelInput::Image),
            _ => None,
        })
        .collect()
}

fn parse_gateway_classifier_model(
    provider_id: &str,
    base_url: &str,
    raw: &Value,
) -> Option<ClassifierModelSpec> {
    let object = raw.as_object()?;
    let id = object.get("id")?.as_str()?;
    let name = object.get("name")?.as_str()?;
    let context_window = object.get("contextWindow")?.as_u64()?;
    let input_array = object.get("input")?.as_array()?;
    let cost_val = object.get("cost")?;
    if !cost_val.is_object() {
        return None;
    }
    let cost: ModelCost = serde_json::from_value(cost_val.clone()).ok()?;
    let mut spec = ClassifierModelSpec::new(provider_id, id, name, "pi-decision");
    spec.base_url = Some(base_url.to_owned());
    spec.input = parse_modalities(input_array);
    spec.cost = cost;
    spec.context_window = context_window;
    if let Some(limits) = object.get("inputLimits")
        && let Ok(parsed) = serde_json::from_value(limits.clone())
    {
        spec.input_limits = Some(parsed);
    }
    Some(spec)
}

fn parse_gateway_image_model(
    provider_id: &str,
    base_url: &str,
    raw: &Value,
) -> Option<ImageModelSpec> {
    let object = raw.as_object()?;
    let id = object.get("id")?.as_str()?;
    let name = object.get("name")?.as_str()?;
    let input_array = object.get("input")?.as_array()?;
    let output_array = object.get("output")?.as_array()?;
    let output = parse_modalities(output_array);
    if !output.contains(&ModelInput::Image) {
        return None;
    }
    let cost_val = object.get("cost")?;
    if !cost_val.is_object() {
        return None;
    }
    let cost: ModelCost = serde_json::from_value(cost_val.clone()).ok()?;
    let mut spec = ImageModelSpec::new(provider_id, id, name, "pi-image");
    spec.base_url = Some(base_url.to_owned());
    spec.input = parse_modalities(input_array);
    spec.output = output;
    spec.cost = cost;
    if let Some(limits) = object.get("inputLimits")
        && let Ok(parsed) = serde_json::from_value(limits.clone())
    {
        spec.input_limits = Some(parsed);
    }
    Some(spec)
}

pub fn parse_radius_models_from_config(
    provider_id: &str,
    config: &RadiusGatewayConfig,
) -> Vec<ModelSpec> {
    config
        .models
        .iter()
        .filter_map(|raw| parse_gateway_chat_model(provider_id, &config.base_url, raw))
        .collect()
}

pub fn parse_radius_all_models_from_config(
    provider_id: &str,
    config: &RadiusGatewayConfig,
) -> Vec<AnyModelSpec> {
    let mut all = config
        .models
        .iter()
        .filter_map(|raw| parse_gateway_chat_model(provider_id, &config.base_url, raw))
        .map(AnyModelSpec::Chat)
        .collect::<Vec<_>>();
    all.extend(
        config
            .decision
            .iter()
            .filter_map(|raw| parse_gateway_classifier_model(provider_id, &config.base_url, raw))
            .map(AnyModelSpec::Classifier),
    );
    all.extend(
        config
            .images
            .iter()
            .filter_map(|raw| parse_gateway_image_model(provider_id, &config.base_url, raw))
            .map(AnyModelSpec::Image),
    );
    all
}

pub fn read_models_store_all_models(
    agent_dir: &Path,
    provider_id: &str,
) -> Option<Vec<AnyModelSpec>> {
    let path = agent_dir.join("models-store.json");
    let content = std::fs::read_to_string(path).ok()?;
    let content = content.strip_prefix('\u{feff}').unwrap_or(&content);
    let store: BTreeMap<String, ModelsStoreEntry> = serde_json::from_str(content).ok()?;
    let entry = store.get(provider_id)?;
    let models = entry
        .models
        .iter()
        .filter_map(|raw| serde_json::from_value::<AnyModelSpec>(raw.clone()).ok())
        .filter(|model| model.provider().as_str() == provider_id)
        .collect::<Vec<_>>();
    Some(models)
}

pub fn write_models_store_all_models(
    agent_dir: &Path,
    provider_id: &str,
    models: &[AnyModelSpec],
) -> Result<(), String> {
    std::fs::create_dir_all(agent_dir).map_err(|error| error.to_string())?;
    let path = agent_dir.join("models-store.json");
    let mut store: BTreeMap<String, ModelsStoreEntry> = match std::fs::read_to_string(&path) {
        Ok(content) => {
            let trimmed = content.strip_prefix('\u{feff}').unwrap_or(&content);
            serde_json::from_str(trimmed).unwrap_or_default()
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => return Err(error.to_string()),
    };
    let serialized_models = models
        .iter()
        .filter_map(|model| serde_json::to_value(model).ok())
        .collect();
    store.insert(
        provider_id.to_owned(),
        ModelsStoreEntry {
            models: serialized_models,
            checked_at: pi_utils::time::unix_timestamp_ms_u64(),
        },
    );
    let encoded = serde_json::to_string_pretty(&store).map_err(|error| error.to_string())?;
    let temp = agent_dir.join(format!(
        ".models-store.json.tmp.{}.{}",
        std::process::id(),
        pi_utils::time::unix_timestamp_ms_u64()
    ));
    std::fs::write(&temp, format!("{encoded}\n")).map_err(|error| error.to_string())?;
    std::fs::rename(&temp, &path).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        error.to_string()
    })
}

/// Resolves dynamic Radius all-type models when a cached `models-store.json` entry or
/// legacy OAuth `gatewayConfig` exists. Returns `None` when no dynamic catalog is known yet,
/// allowing callers to keep the static baseline on the default gateway.
pub fn resolve_radius_dynamic_all_models(
    provider_id: &str,
    cached: Option<Vec<AnyModelSpec>>,
    legacy_gateway_config: Option<&Value>,
) -> Option<Vec<AnyModelSpec>> {
    if let Some(stored) = cached {
        return Some(stored);
    }
    if let Some(legacy) = legacy_gateway_config
        && let Ok(parsed) = serde_json::from_value::<RadiusGatewayConfig>(legacy.clone())
    {
        let all = parse_radius_all_models_from_config(provider_id, &parsed);
        if !all.is_empty() {
            return Some(all);
        }
    }
    None
}

pub fn read_models_store_chat_models(
    agent_dir: &Path,
    provider_id: &str,
) -> Option<Vec<ModelSpec>> {
    let path = agent_dir.join("models-store.json");
    let content = std::fs::read_to_string(path).ok()?;
    let content = content.strip_prefix('\u{feff}').unwrap_or(&content);
    let store: BTreeMap<String, ModelsStoreEntry> = serde_json::from_str(content).ok()?;
    let entry = store.get(provider_id)?;
    let models = entry
        .models
        .iter()
        .filter(|raw| raw.get("type").and_then(Value::as_str).unwrap_or("chat") == "chat")
        .filter_map(|raw| serde_json::from_value::<ModelSpec>(raw.clone()).ok())
        .filter(|model| model.provider.as_str() == provider_id)
        .collect::<Vec<_>>();
    Some(models)
}

pub fn write_models_store_chat_models(
    agent_dir: &Path,
    provider_id: &str,
    models: &[ModelSpec],
) -> Result<(), String> {
    std::fs::create_dir_all(agent_dir).map_err(|error| error.to_string())?;
    let path = agent_dir.join("models-store.json");
    let mut store: BTreeMap<String, ModelsStoreEntry> = match std::fs::read_to_string(&path) {
        Ok(content) => {
            let trimmed = content.strip_prefix('\u{feff}').unwrap_or(&content);
            serde_json::from_str(trimmed).unwrap_or_default()
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => return Err(error.to_string()),
    };
    let serialized_models = models
        .iter()
        .filter_map(|model| serde_json::to_value(model).ok())
        .collect();
    store.insert(
        provider_id.to_owned(),
        ModelsStoreEntry {
            models: serialized_models,
            checked_at: pi_utils::time::unix_timestamp_ms_u64(),
        },
    );
    let encoded = serde_json::to_string_pretty(&store).map_err(|error| error.to_string())?;
    let temp = agent_dir.join(format!(
        ".models-store.json.tmp.{}.{}",
        std::process::id(),
        pi_utils::time::unix_timestamp_ms_u64()
    ));
    std::fs::write(&temp, format!("{encoded}\n")).map_err(|error| error.to_string())?;
    std::fs::rename(&temp, &path).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        error.to_string()
    })
}

/// Resolves initial Radius chat models from caller-supplied cached models, legacy metadata,
/// or the checked-in baseline without performing any filesystem I/O.
pub fn resolve_radius_models(
    provider_id: &str,
    gateway: &str,
    cached: Option<Vec<ModelSpec>>,
    legacy_gateway_config: Option<&Value>,
) -> Vec<ModelSpec> {
    if let Some(stored) = cached {
        return stored;
    }
    if let Some(legacy) = legacy_gateway_config
        && let Ok(parsed) = serde_json::from_value::<RadiusGatewayConfig>(legacy.clone())
    {
        let models = parse_radius_models_from_config(provider_id, &parsed);
        if !models.is_empty() {
            return models;
        }
    }
    radius_baseline_models_for(provider_id, gateway)
}

/// Fetches live Radius `/v1/config` models (chat, decision, and image) over HTTP without writing
/// local cache files. Returns `(Some(all_models), true)` when refreshed over the network, or
/// `(fallback, false)` when skipped due to missing credentials or offline mode.
pub async fn fetch_radius_catalog_all_models(
    provider_id: &str,
    gateway: &str,
    api_key: Option<&str>,
    headers: &BTreeMap<String, String>,
    proxy: Option<&str>,
    offline: bool,
    fallback: Option<Vec<AnyModelSpec>>,
) -> Result<(Option<Vec<AnyModelSpec>>, bool), String> {
    let gateway = normalize_radius_gateway_url(gateway);
    let Some(api_key) = api_key.map(str::trim).filter(|key| !key.is_empty()) else {
        return Ok((fallback, false));
    };
    if offline {
        return Ok((fallback, false));
    }

    pi_provider::ensure_default_tls_provider();
    let mut builder = Client::builder().timeout(Duration::from_secs(15));
    if let Some(proxy) = proxy.map(str::trim).filter(|proxy| !proxy.is_empty()) {
        builder = builder.proxy(reqwest::Proxy::all(proxy).map_err(|error| error.to_string())?);
    }
    let client = builder.build().map_err(|error| error.to_string())?;
    let mut request = client
        .get(format!("{gateway}/v1/config"))
        .header("accept", "application/json")
        .bearer_auth(api_key);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("Could not load Radius config from {gateway}: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let trimmed = body.trim();
        let snippet: String = trimmed.chars().take(512).collect();
        return Err(format!(
            "Could not load Radius config from {gateway}: {}: {snippet}",
            status.as_u16()
        ));
    }
    let config: RadiusGatewayConfig = response
        .json()
        .await
        .map_err(|_| format!("Invalid Radius config from {gateway}"))?;
    if config.base_url.trim().is_empty() {
        return Err(format!("Invalid Radius config from {gateway}"));
    }
    Ok((
        Some(parse_radius_all_models_from_config(provider_id, &config)),
        true,
    ))
}

/// Fetches live Radius `/v1/config` models over HTTP without writing local cache files.
/// Returns `(models, true)` when refreshed over the network, or `(fallback, false)` when
/// skipped due to missing credentials or offline mode.
pub async fn fetch_radius_catalog_models(
    provider_id: &str,
    gateway: &str,
    api_key: Option<&str>,
    headers: &BTreeMap<String, String>,
    proxy: Option<&str>,
    offline: bool,
    fallback: Vec<ModelSpec>,
) -> Result<(Vec<ModelSpec>, bool), String> {
    match fetch_radius_catalog_all_models(
        provider_id,
        gateway,
        api_key,
        headers,
        proxy,
        offline,
        None,
    )
    .await?
    {
        (Some(all), true) => {
            let chats = all
                .into_iter()
                .filter_map(|m| match m {
                    AnyModelSpec::Chat(chat) => Some(chat),
                    _ => None,
                })
                .collect();
            Ok((chats, true))
        }
        _ => Ok((fallback, false)),
    }
}

pub fn initial_radius_models(
    agent_dir: &Path,
    provider_id: &str,
    gateway: &str,
    legacy_gateway_config: Option<&Value>,
) -> Vec<ModelSpec> {
    if let Some(stored) = read_models_store_chat_models(agent_dir, provider_id) {
        return stored;
    }
    if let Some(legacy) = legacy_gateway_config
        && let Ok(parsed) = serde_json::from_value::<RadiusGatewayConfig>(legacy.clone())
    {
        let models = parse_radius_models_from_config(provider_id, &parsed);
        if !models.is_empty() {
            let _ = write_models_store_chat_models(agent_dir, provider_id, &models);
            return models;
        }
    }
    radius_baseline_models_for(provider_id, gateway)
}

pub struct RadiusCatalogRefresh<'a> {
    pub agent_dir: &'a Path,
    pub provider_id: &'a str,
    pub gateway: &'a str,
    pub api_key: Option<&'a str>,
    pub headers: &'a BTreeMap<String, String>,
    pub proxy: Option<&'a str>,
    pub offline: bool,
    pub legacy_gateway_config: Option<&'a Value>,
}

pub async fn refresh_radius_catalog(
    request: RadiusCatalogRefresh<'_>,
) -> Result<Vec<ModelSpec>, String> {
    let RadiusCatalogRefresh {
        agent_dir,
        provider_id,
        gateway,
        api_key,
        headers,
        proxy,
        offline,
        legacy_gateway_config,
    } = request;
    let gateway = normalize_radius_gateway_url(gateway);
    let fallback = initial_radius_models(agent_dir, provider_id, &gateway, legacy_gateway_config);
    let (all_models, refreshed) = fetch_radius_catalog_all_models(
        provider_id,
        &gateway,
        api_key,
        headers,
        proxy,
        offline,
        None,
    )
    .await?;
    if let (Some(all_models), true) = (all_models, refreshed) {
        write_models_store_all_models(agent_dir, provider_id, &all_models)?;
        let chats = all_models
            .into_iter()
            .filter_map(|model| match model {
                AnyModelSpec::Chat(chat) => Some(chat),
                _ => None,
            })
            .collect();
        return Ok(chats);
    }
    Ok(fallback)
}

pub struct RadiusPlugin {
    id: ProviderId,
    provider: Arc<dyn Provider>,
    models: Vec<ModelSpec>,
}

impl RadiusPlugin {
    pub fn new_with_transport(
        id: impl Into<ProviderId>,
        name: impl Into<String>,
        gateway: &str,
        api_key: Option<String>,
        models: Vec<ModelSpec>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, ProviderError> {
        let id = id.into();
        let name = name.into();
        let base_url = format!("{}/v1", normalize_radius_gateway_url(gateway));
        let mut config = match api_key.filter(|key| !key.trim().is_empty()) {
            Some(key) => PiMessagesConfig::new(base_url, key),
            None => PiMessagesConfig::without_api_key(base_url),
        };
        config.provider_id = id.clone();
        config.provider_name = name;
        let provider = PiMessagesProvider::with_transport(config, transport)?;
        Ok(Self {
            id,
            provider: Arc::new(provider),
            models,
        })
    }

    pub fn with_credential_source(
        mut self,
        name: String,
        gateway: String,
        source: Arc<dyn CredentialSource>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        let id = self.id.clone();
        let base_url = format!("{}/v1", normalize_radius_gateway_url(&gateway));
        self.provider = Arc::new(CredentialProvider::new(
            self.provider,
            source,
            move |credential| {
                let key = credential
                    .map(|value| value.secret.trim())
                    .filter(|secret| !secret.is_empty())
                    .map(str::to_owned);
                let mut config = match key {
                    Some(key) => PiMessagesConfig::new(base_url.clone(), key),
                    None => PiMessagesConfig::without_api_key(base_url.clone()),
                };
                config.provider_id = id.clone();
                config.provider_name = name.clone();
                Ok(Arc::new(PiMessagesProvider::with_transport(
                    config,
                    Arc::clone(&transport),
                )?))
            },
        ));
        self
    }

    pub fn discover() -> Result<Self, ProviderError> {
        let gateway = radius_gateway_url();
        let models = radius_baseline_models_for(RADIUS_PROVIDER_ID, &gateway);
        Self::new_with_transport(
            RADIUS_PROVIDER_ID,
            "Radius",
            &gateway,
            std::env::var("RADIUS_API_KEY").ok(),
            models,
            Arc::new(ReqwestTransport::new()),
        )
    }
}

#[pi_plugin::provider_plugin]
impl ProviderPlugin for RadiusPlugin {
    fn id(&self) -> PluginId {
        PluginId::new(format!("{}-provider", self.id))
    }

    fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_provider(self.provider.clone())?;
        for model in &self.models {
            context.register_model(model.clone())?;
        }
        Ok(())
    }
}

pub mod oauth {
    use super::*;

    const OAUTH_CLIENT_ID: &str = "pi-gateway";
    const OAUTH_SCOPE: &str = "gateway offline_access";
    const TOKEN_EXPIRY_SKEW_MS: u64 = 60_000;
    const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

    #[derive(Debug, Clone)]
    pub struct Credential {
        pub access: String,
        pub refresh: String,
        pub expires: u64,
        pub scope: Option<String>,
    }

    #[derive(Debug, Clone)]
    pub struct DeviceAuthorization {
        pub device_code: String,
        pub user_code: String,
        pub verification_uri: String,
        pub interval: u64,
        pub expires_in: u64,
        gateway: String,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Discovery {
        authorization_endpoint: Option<String>,
    }

    #[derive(Deserialize)]
    struct TokenResponse {
        access_token: String,
        refresh_token: String,
        expires_in: u64,
        scope: Option<String>,
    }

    #[derive(Deserialize)]
    struct RawDeviceResponse {
        device_code: Option<String>,
        user_code: Option<String>,
        verification_uri: Option<String>,
        expires_in: Option<u64>,
        interval: Option<u64>,
    }

    fn client() -> Client {
        pi_provider::ensure_default_tls_provider();
        Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .expect("TLS HTTP client")
    }

    fn trusted_url(value: &str) -> Option<String> {
        let url = Url::parse(value).ok()?;
        if url.scheme() != "https"
            && !(url.scheme() == "http"
                && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
        {
            return None;
        }
        if !url.username().is_empty() || url.password().is_some() {
            return None;
        }
        Some(url.to_string())
    }

    fn format_oauth_error(prefix: &str, status: u16, body: &str) -> (Option<String>, String) {
        if let Ok(parsed) = serde_json::from_str::<Value>(body) {
            let code = parsed
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let desc = parsed.get("error_description").and_then(Value::as_str);
            let detail = match (code.as_deref(), desc) {
                (Some(code), Some(desc)) if !desc.is_empty() => format!("{code}: {desc}"),
                (Some(code), _) => code.to_owned(),
                (None, Some(desc)) if !desc.is_empty() => desc.to_owned(),
                _ => status.to_string(),
            };
            return (code, format!("{prefix}: {detail}"));
        }
        let detail = if body.trim().is_empty() {
            status.to_string()
        } else {
            body.trim().to_owned()
        };
        (None, format!("{prefix}: {detail}"))
    }

    pub async fn discover_authorization_endpoint(gateway: &str) -> Result<String, String> {
        let gateway = normalize_radius_gateway_url(gateway);
        trusted_url(&gateway).ok_or_else(|| format!("Untrusted Radius gateway URL: {gateway}"))?;
        let response = client()
            .get(format!("{gateway}/v1/oauth"))
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(format!(
                "Could not load Radius OAuth config from {gateway}: {} {}",
                status.as_u16(),
                text.trim()
            ));
        }
        let discovery: Discovery = response
            .json()
            .await
            .map_err(|_| format!("Invalid Radius OAuth config from {gateway}"))?;
        discovery
            .authorization_endpoint
            .as_deref()
            .and_then(trusted_url)
            .ok_or_else(|| format!("Invalid Radius OAuth config from {gateway}"))
    }

    pub fn build_authorization_url(
        authorization_endpoint: &str,
        redirect_uri: &str,
        code_challenge: &str,
        state: &str,
    ) -> Result<String, String> {
        let mut url = Url::parse(authorization_endpoint)
            .map_err(|error| format!("Invalid Radius authorization endpoint: {error}"))?;
        url.query_pairs_mut()
            .clear()
            .append_pair("response_type", "code")
            .append_pair("client_id", OAUTH_CLIENT_ID)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("scope", OAUTH_SCOPE)
            .append_pair("code_challenge", code_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("handoff", "url")
            .append_pair("state", state);
        Ok(url.to_string())
    }

    async fn request_oauth_token(
        gateway: &str,
        fields: &[(&str, &str)],
    ) -> Result<Credential, (Option<String>, String)> {
        let gateway = normalize_radius_gateway_url(gateway);
        let response = client()
            .post(format!("{gateway}/v1/oauth/token"))
            .header("accept", "application/json")
            .form(fields)
            .send()
            .await
            .map_err(|error| (None, error.to_string()))?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format_oauth_error(
                "Radius OAuth token request failed",
                status.as_u16(),
                &body,
            ));
        }
        let parsed: TokenResponse = serde_json::from_str(&body)
            .map_err(|_| (None, "Invalid Radius OAuth token response".to_owned()))?;
        if parsed.access_token.is_empty() || parsed.refresh_token.is_empty() {
            return Err((None, "Incomplete Radius OAuth token response".to_owned()));
        }
        let now = pi_utils::time::unix_timestamp_ms_u64();
        let expires = now
            .saturating_add(parsed.expires_in.saturating_mul(1000))
            .saturating_sub(TOKEN_EXPIRY_SKEW_MS);
        Ok(Credential {
            access: parsed.access_token,
            refresh: parsed.refresh_token,
            expires,
            scope: parsed.scope,
        })
    }

    pub async fn exchange_authorization_code(
        gateway: &str,
        redirect_uri: &str,
        code: &str,
        code_verifier: &str,
    ) -> Result<Credential, String> {
        request_oauth_token(
            gateway,
            &[
                ("grant_type", "authorization_code"),
                ("client_id", OAUTH_CLIENT_ID),
                ("redirect_uri", redirect_uri),
                ("code", code),
                ("code_verifier", code_verifier),
            ],
        )
        .await
        .map_err(|(_, message)| message)
    }

    pub async fn start_device_authorization(gateway: &str) -> Result<DeviceAuthorization, String> {
        let gateway = normalize_radius_gateway_url(gateway);
        trusted_url(&gateway).ok_or_else(|| format!("Untrusted Radius gateway URL: {gateway}"))?;
        let response = client()
            .post(format!("{gateway}/v1/oauth/device"))
            .header("accept", "application/json")
            .form(&[("client_id", OAUTH_CLIENT_ID), ("scope", OAUTH_SCOPE)])
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format_oauth_error(
                "Radius OAuth device authorization failed",
                status.as_u16(),
                &body,
            )
            .1);
        }
        let raw: RawDeviceResponse = serde_json::from_str(&body)
            .map_err(|_| "Invalid Radius OAuth device authorization response".to_owned())?;
        let (Some(device_code), Some(user_code), Some(raw_uri), Some(expires_in)) = (
            raw.device_code.filter(|v| !v.is_empty()),
            raw.user_code.filter(|v| !v.is_empty()),
            raw.verification_uri,
            raw.expires_in.filter(|v| *v > 0),
        ) else {
            return Err(
                "Radius OAuth device authorization response is missing required fields".into(),
            );
        };
        let verification_uri = trusted_url(&raw_uri).ok_or_else(|| {
            "Untrusted verification_uri in Radius OAuth device authorization response".to_owned()
        })?;
        Ok(DeviceAuthorization {
            device_code,
            user_code,
            verification_uri,
            interval: raw.interval.unwrap_or(5).max(1),
            expires_in,
            gateway,
        })
    }

    pub async fn poll_device_authorization(
        device: &DeviceAuthorization,
    ) -> Result<Credential, String> {
        let mut interval = device.interval.max(1);
        tokio::time::timeout(Duration::from_secs(device.expires_in.max(1)), async {
            loop {
                tokio::time::sleep(Duration::from_secs(interval)).await;
                match request_oauth_token(
                    &device.gateway,
                    &[
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                        ("client_id", OAUTH_CLIENT_ID),
                        ("device_code", device.device_code.as_str()),
                    ],
                )
                .await
                {
                    Ok(credential) => return Ok(credential),
                    Err((Some(code), _)) if code == "authorization_pending" => {}
                    Err((Some(code), _)) if code == "slow_down" => {
                        interval += 5;
                    }
                    Err((Some(code), _)) if code == "expired_token" => {
                        return Err("Device authorization expired.".into());
                    }
                    Err((Some(code), _)) if code == "access_denied" => {
                        return Err("Device authorization was denied.".into());
                    }
                    Err((_, message)) => return Err(message),
                }
            }
        })
        .await
        .map_err(|_| "Device authorization expired.".to_owned())?
    }

    pub async fn refresh(gateway: &str, refresh_token: &str) -> Result<Credential, String> {
        request_oauth_token(
            gateway,
            &[
                ("grant_type", "refresh_token"),
                ("client_id", OAUTH_CLIENT_ID),
                ("refresh_token", refresh_token),
            ],
        )
        .await
        .map_err(|(_, message)| message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
        let mut bytes = Vec::new();
        loop {
            let mut buffer = [0u8; 2048];
            let count = socket.read(&mut buffer).await.unwrap();
            assert!(count > 0);
            bytes.extend_from_slice(&buffer[..count]);
            if let Some(end) = bytes.windows(4).position(|value| value == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                let length: usize = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .map(|value| value.trim().parse().unwrap())
                    .unwrap_or(0);
                if bytes.len() >= end + 4 + length {
                    break;
                }
            }
        }
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn baseline_catalog_is_scoped_to_default_gateway_only() {
        let default_models = radius_baseline_models_for("radius", DEFAULT_RADIUS_GATEWAY);
        assert!(
            default_models
                .iter()
                .any(|model| model.id.as_str() == "balanced" && model.api == "pi-messages")
        );
        let custom_models = radius_baseline_models_for("radius-dev", "http://127.0.0.1:8788");
        assert!(custom_models.is_empty());
    }

    struct TestDir(std::path::PathBuf);
    impl TestDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "pi-rs-radius-test-{tag}-{}-{}",
                std::process::id(),
                pi_utils::time::unix_timestamp_ms_u64()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn catalog_refresh_replaces_baseline_persists_models_store_and_handles_empty_org() {
        let dir = TestDir::new("refresh");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for body in [
                json!({
                    "baseUrl": "https://radius.example/v1",
                    "models": [
                        {
                            "id": "balanced",
                            "name": "Fresh Balanced",
                            "reasoning": true,
                            "input": ["text"],
                            "cost": { "input": 1.0, "output": 2.0, "cacheRead": 0.1, "cacheWrite": 0.0 },
                            "contextWindow": 424242,
                            "maxTokens": 32000
                        },
                        {
                            "id": "org-only",
                            "name": "Org Only",
                            "reasoning": false,
                            "input": ["text", "image"],
                            "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0 },
                            "contextWindow": 128000,
                            "maxTokens": 16000
                        }
                    ]
                }),
                json!({
                    "baseUrl": "https://radius.example/v1",
                    "models": []
                }),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let req = read_request(&mut socket).await;
                assert!(req.starts_with("GET /v1/config "));
                assert!(
                    req.to_ascii_lowercase()
                        .contains("authorization: bearer radius-key")
                );
                let body = body.to_string();
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });

        let refreshed = refresh_radius_catalog(RadiusCatalogRefresh {
            agent_dir: dir.path(),
            provider_id: "radius",
            gateway: &gateway,
            api_key: Some("radius-key"),
            headers: &BTreeMap::new(),
            proxy: None,
            offline: false,
            legacy_gateway_config: None,
        })
        .await
        .unwrap();
        assert_eq!(
            refreshed.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["balanced", "org-only"]
        );
        assert_eq!(refreshed[0].name, "Fresh Balanced");
        assert_eq!(
            refreshed[0].base_url.as_deref(),
            Some("https://radius.example/v1")
        );

        // Offline reload restores persisted models-store.json without network access.
        let cached = refresh_radius_catalog(RadiusCatalogRefresh {
            agent_dir: dir.path(),
            provider_id: "radius",
            gateway: DEFAULT_RADIUS_GATEWAY,
            api_key: Some("radius-key"),
            headers: &BTreeMap::new(),
            proxy: None,
            offline: true,
            legacy_gateway_config: None,
        })
        .await
        .unwrap();
        assert_eq!(
            cached.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["balanced", "org-only"]
        );

        // Empty org catalog replaces cached catalog with zero models.
        let disabled = refresh_radius_catalog(RadiusCatalogRefresh {
            agent_dir: dir.path(),
            provider_id: "radius",
            gateway: &gateway,
            api_key: Some("radius-key"),
            headers: &BTreeMap::new(),
            proxy: None,
            offline: false,
            legacy_gateway_config: None,
        })
        .await
        .unwrap();
        assert!(disabled.is_empty());

        server.await.unwrap();
    }

    #[tokio::test]
    async fn oauth_discovery_code_exchange_device_flow_and_refresh_match_radius_contract() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = format!("http://{}", listener.local_addr().unwrap());
        let auth_endpoint = format!("{gateway}/authorize");
        let server = tokio::spawn(async move {
            for (expected_prefix, status, body) in [
                (
                    "GET /v1/oauth ",
                    "200 OK",
                    json!({ "authorizationEndpoint": auth_endpoint }),
                ),
                (
                    "POST /v1/oauth/token ",
                    "200 OK",
                    json!({
                        "access_token": "browser-access",
                        "refresh_token": "browser-refresh",
                        "expires_in": 3600,
                        "scope": "gateway offline_access"
                    }),
                ),
                (
                    "POST /v1/oauth/device ",
                    "200 OK",
                    json!({
                        "device_code": "rad-dev-1",
                        "user_code": "RAD-9999",
                        "verification_uri": "https://radius.pi.dev/device",
                        "expires_in": 30,
                        "interval": 1
                    }),
                ),
                (
                    "POST /v1/oauth/token ",
                    "400 Bad Request",
                    json!({ "error": "authorization_pending" }),
                ),
                (
                    "POST /v1/oauth/token ",
                    "200 OK",
                    json!({
                        "access_token": "device-access",
                        "refresh_token": "device-refresh",
                        "expires_in": 3600
                    }),
                ),
                (
                    "POST /v1/oauth/token ",
                    "200 OK",
                    json!({
                        "access_token": "rotated-access",
                        "refresh_token": "rotated-refresh",
                        "expires_in": 3600
                    }),
                ),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let req = read_request(&mut socket).await;
                assert!(
                    req.starts_with(expected_prefix),
                    "unexpected request: {req}"
                );
                let body = body.to_string();
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });

        let discovered = oauth::discover_authorization_endpoint(&gateway)
            .await
            .unwrap();
        let url = oauth::build_authorization_url(
            &discovered,
            RADIUS_REDIRECT_URI,
            "challenge-123",
            "state-456",
        )
        .unwrap();
        assert!(url.contains("client_id=pi-gateway"));
        assert!(url.contains("handoff=url"));
        assert!(url.contains("code_challenge=challenge-123"));

        let browser_cred = oauth::exchange_authorization_code(
            &gateway,
            RADIUS_REDIRECT_URI,
            "auth-code-1",
            "verifier-123",
        )
        .await
        .unwrap();
        assert_eq!(browser_cred.access, "browser-access");

        let device = oauth::start_device_authorization(&gateway).await.unwrap();
        let device_cred = oauth::poll_device_authorization(&device).await.unwrap();
        assert_eq!(device_cred.access, "device-access");

        let rotated = oauth::refresh(&gateway, &device_cred.refresh)
            .await
            .unwrap();
        assert_eq!(rotated.access, "rotated-access");
        assert_eq!(rotated.refresh, "rotated-refresh");

        server.await.unwrap();
    }
}
