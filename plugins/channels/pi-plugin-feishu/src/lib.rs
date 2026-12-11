#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

//! Pure-Rust native Feishu / Lark channel plugin for `pi-daemon`.

pub(crate) mod attachments;
pub(crate) mod auth;
pub(crate) mod inbound;
pub(crate) mod ws_client;
pub(crate) mod ws_proto;

use std::fmt;
use std::path::PathBuf;

use pi_plugin::PrepareError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use url::Url;

/// Default logical channel identifier for Feishu / Lark touchpoints.
pub const FEISHU_CHANNEL_ID: &str = "feishu";
/// Default China Open Platform base URL.
pub const FEISHU_OPEN_BASE_URL: &str = "https://open.feishu.cn";
/// Default International Lark Open Platform base URL.
pub const LARK_OPEN_BASE_URL: &str = "https://open.larksuite.com";

pub const DEFAULT_THROTTLE_MS: u64 = 300;
pub const DEFAULT_MAX_INBOUND_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub const DEFAULT_MAX_INBOUND_FILE_BYTES: u64 = 20 * 1024 * 1024;
pub const DEFAULT_IMAGE_ONLY_DEBOUNCE_MS: u64 = 0;
pub const DEFAULT_ATTACHMENT_RETENTION_DAYS: u64 = 7;

/// Interactive card rendering mode for live progress updates and replies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum FeishuCardMode {
    /// Prefer CardKit v1 (`streaming_mode: true`) and auto-fallback to `PATCH /im/v1/messages/:id`.
    #[default]
    Auto,
    /// Always use CardKit v1 streaming cards.
    #[serde(alias = "cardkit")]
    CardKit,
    /// Always use `PATCH /im/v1/messages/:id` updates.
    Patch,
}

/// Configuration for the Feishu / Lark channel plugin.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct FeishuOptions {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_channel_id")]
    pub channel_id: String,
    #[serde(default = "default_domain")]
    pub domain: String,
    #[serde(default)]
    pub app_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_secret_env: Option<String>,
    #[serde(default)]
    pub card_mode: FeishuCardMode,
    #[serde(default)]
    pub follow_up_without_mention: bool,
    #[serde(default = "default_throttle_ms")]
    pub throttle_ms: u64,
    #[serde(default = "default_max_inbound_image_bytes")]
    pub max_inbound_image_bytes: u64,
    #[serde(default = "default_max_inbound_file_bytes")]
    pub max_inbound_file_bytes: u64,
    #[serde(default = "default_image_only_debounce_ms")]
    pub image_only_debounce_ms: u64,
    #[serde(default = "default_attachment_retention_days")]
    pub attachment_retention_days: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_dir: Option<PathBuf>,
}

impl Default for FeishuOptions {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            channel_id: default_channel_id(),
            domain: default_domain(),
            app_id: String::new(),
            app_secret: None,
            app_secret_env: None,
            card_mode: FeishuCardMode::default(),
            follow_up_without_mention: false,
            throttle_ms: default_throttle_ms(),
            max_inbound_image_bytes: default_max_inbound_image_bytes(),
            max_inbound_file_bytes: default_max_inbound_file_bytes(),
            image_only_debounce_ms: default_image_only_debounce_ms(),
            attachment_retention_days: default_attachment_retention_days(),
            attachment_dir: None,
        }
    }
}

impl fmt::Debug for FeishuOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FeishuOptions")
            .field("enabled", &self.enabled)
            .field("channel_id", &self.channel_id)
            .field("domain", &self.domain)
            .field("app_id", &self.app_id)
            .field(
                "app_secret",
                &self.app_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("app_secret_env", &self.app_secret_env)
            .field("card_mode", &self.card_mode)
            .field("follow_up_without_mention", &self.follow_up_without_mention)
            .field("throttle_ms", &self.throttle_ms)
            .field("max_inbound_image_bytes", &self.max_inbound_image_bytes)
            .field("max_inbound_file_bytes", &self.max_inbound_file_bytes)
            .field("image_only_debounce_ms", &self.image_only_debounce_ms)
            .field("attachment_retention_days", &self.attachment_retention_days)
            .field("attachment_dir", &self.attachment_dir)
            .finish()
    }
}

impl FeishuOptions {
    /// Resolves `domain` (`"feishu"`, `"lark"`, or a custom `http(s)://` URL) to a normalized base URL.
    pub fn resolve_base_url(&self) -> Result<String, PrepareError> {
        let trimmed = self.domain.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("feishu") {
            return Ok(FEISHU_OPEN_BASE_URL.to_owned());
        }
        if trimmed.eq_ignore_ascii_case("lark") {
            return Ok(LARK_OPEN_BASE_URL.to_owned());
        }

        let parsed = Url::parse(trimmed).map_err(|error| {
            PrepareError::InvalidOptions(format!(
                "invalid Feishu domain `{trimmed}`: expected `feishu`, `lark`, or an http(s) URL ({error})"
            ))
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(PrepareError::InvalidOptions(format!(
                "invalid Feishu domain scheme `{}`: expected `http` or `https`",
                parsed.scheme()
            )));
        }
        if parsed.host_str().is_none() {
            return Err(PrepareError::InvalidOptions(
                "Feishu domain URL must include a host".to_owned(),
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(PrepareError::InvalidOptions(
                "Feishu domain URL must not embed credentials".to_owned(),
            ));
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(PrepareError::InvalidOptions(
                "Feishu domain URL must not include a query string or fragment".to_owned(),
            ));
        }

        Ok(parsed.as_str().trim_end_matches('/').to_owned())
    }

    /// Resolves the app secret from `app_secret_env` (preferred) or inline `app_secret`.
    pub fn resolve_app_secret(&self) -> Result<String, PrepareError> {
        if let Some(raw_var) = self.app_secret_env.as_deref() {
            let var_name = raw_var.trim();
            if var_name.is_empty() {
                return Err(PrepareError::InvalidOptions(
                    "Feishu appSecretEnv must not be empty".to_owned(),
                ));
            }
            let value = std::env::var(var_name).map_err(|_| {
                PrepareError::InvalidOptions(format!("Feishu appSecretEnv `{var_name}` is not set"))
            })?;
            let secret = value.trim();
            if secret.is_empty() {
                return Err(PrepareError::InvalidOptions(format!(
                    "Feishu appSecretEnv `{var_name}` is empty"
                )));
            }
            return Ok(secret.to_owned());
        }

        if let Some(raw_secret) = self.app_secret.as_deref() {
            let secret = raw_secret.trim();
            if secret.is_empty() {
                return Err(PrepareError::InvalidOptions(
                    "Feishu appSecret must not be empty".to_owned(),
                ));
            }
            return Ok(secret.to_owned());
        }

        Err(PrepareError::InvalidOptions(
            "Feishu requires either appSecretEnv or appSecret".to_owned(),
        ))
    }

    /// Resolves the local staging directory for inbound Feishu attachments.
    ///
    /// Precedence: explicit `attachment_dir` -> `$PI_AGENT_DIR/daemon/attachments/feishu`
    /// -> `$HOME/.pi/agent/daemon/attachments/feishu` -> `<temp_dir>/pi-daemon/attachments/feishu`.
    pub fn resolve_attachment_dir(&self) -> PathBuf {
        if let Some(dir) = &self.attachment_dir
            && !dir.as_os_str().is_empty()
        {
            return dir.clone();
        }
        if let Some(agent_dir) = std::env::var_os("PI_AGENT_DIR").filter(|v| !v.is_empty()) {
            return PathBuf::from(agent_dir)
                .join("daemon")
                .join("attachments")
                .join(FEISHU_CHANNEL_ID);
        }
        if let Some(home) = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|v| !v.is_empty())
        {
            return PathBuf::from(home)
                .join(".pi")
                .join("agent")
                .join("daemon")
                .join("attachments")
                .join(FEISHU_CHANNEL_ID);
        }
        std::env::temp_dir()
            .join("pi-daemon")
            .join("attachments")
            .join(FEISHU_CHANNEL_ID)
    }

    /// Validates required identity, domain, and secret configuration fields.
    pub fn validate(&self) -> Result<(), PrepareError> {
        if self.channel_id.trim().is_empty() {
            return Err(PrepareError::InvalidOptions(
                "Feishu channelId must not be empty".to_owned(),
            ));
        }
        if self.app_id.trim().is_empty() {
            return Err(PrepareError::InvalidOptions(
                "Feishu appId must not be empty".to_owned(),
            ));
        }
        self.resolve_base_url()?;
        self.resolve_app_secret()?;
        Ok(())
    }
}

fn default_enabled() -> bool {
    true
}

fn default_channel_id() -> String {
    FEISHU_CHANNEL_ID.to_owned()
}

fn default_domain() -> String {
    FEISHU_CHANNEL_ID.to_owned()
}

fn default_throttle_ms() -> u64 {
    DEFAULT_THROTTLE_MS
}

fn default_max_inbound_image_bytes() -> u64 {
    DEFAULT_MAX_INBOUND_IMAGE_BYTES
}

fn default_max_inbound_file_bytes() -> u64 {
    DEFAULT_MAX_INBOUND_FILE_BYTES
}

fn default_image_only_debounce_ms() -> u64 {
    DEFAULT_IMAGE_ONLY_DEBOUNCE_MS
}

fn default_attachment_retention_days() -> u64 {
    DEFAULT_ATTACHMENT_RETENTION_DAYS
}
