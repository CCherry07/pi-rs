#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

//! Pure-Rust native Feishu / Lark channel plugin for `pi-daemon`.

pub(crate) mod attachments;
pub(crate) mod auth;
pub(crate) mod cards;
pub(crate) mod inbound;
pub(crate) mod outbound;
pub(crate) mod thread_context;
pub(crate) mod ws_client;
pub(crate) mod ws_proto;

use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pi_plugin::channel::{
    ChannelCapabilities, ChannelDeliveryError, ChannelPlugin, ChannelRuntimeContext,
    LiveProgressTarget, OutboundDelivery, OutboundReceipt, RunProgressView, ThreadContextMessage,
    ThreadKey,
};
use pi_plugin::{AbortSignal, PluginError, PluginId, PrepareContext, PrepareError, PrepareResult};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::attachments::FeishuAttachmentStore;
use crate::auth::FeishuAuthClient;
use crate::inbound::FeishuInboundRouter;
use crate::outbound::FeishuOutbound;
use crate::ws_client::run_feishu_ws_loop;

/// Canonical plugin identifier for `pi-plugin-feishu`.
pub const FEISHU_PLUGIN_ID: &str = "pi-plugin-feishu";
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

const STARTUP_BOT_INFO_TIMEOUT: Duration = Duration::from_secs(3);
const ATTACHMENT_GC_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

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

/// First-party pure-Rust Feishu / Lark [`ChannelPlugin`] implementation for `pi-daemon`.
pub struct FeishuChannelPlugin {
    options: FeishuOptions,
    auth: FeishuAuthClient,
    attachments: FeishuAttachmentStore,
    inbound: FeishuInboundRouter,
    outbound: FeishuOutbound,
}

impl fmt::Debug for FeishuChannelPlugin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FeishuChannelPlugin")
            .field("options", &self.options)
            .field("auth", &self.auth)
            .finish_non_exhaustive()
    }
}

impl FeishuChannelPlugin {
    /// Validates `options` and constructs a ready-to-publish [`FeishuChannelPlugin`].
    pub fn from_options(mut options: FeishuOptions) -> PrepareResult<Self> {
        options.validate()?;
        options.channel_id = options.channel_id.trim().to_owned();
        options.app_id = options.app_id.trim().to_owned();
        let auth = FeishuAuthClient::from_options(&options)
            .map_err(|err| PrepareError::InvalidOptions(err.to_string()))?;
        let attachments = FeishuAttachmentStore::from_options(&options);
        let inbound = FeishuInboundRouter::new(options.clone(), auth.clone(), attachments.clone());
        let outbound = FeishuOutbound::new(
            options.clone(),
            auth.clone(),
            attachments.clone(),
            inbound.clone(),
        );
        Ok(Self {
            options,
            auth,
            attachments,
            inbound,
            outbound,
        })
    }
}

#[pi_plugin::channel_plugin]
impl ChannelPlugin for FeishuChannelPlugin {
    type Options = FeishuOptions;

    fn prepare(_context: &PrepareContext, options: Self::Options) -> PrepareResult<Option<Self>> {
        if !options.enabled {
            return Ok(None);
        }
        Self::from_options(options).map(Some)
    }

    fn id(&self) -> PluginId {
        PluginId::new(FEISHU_PLUGIN_ID)
    }

    fn channel_id(&self) -> &str {
        &self.options.channel_id
    }

    fn capabilities(&self) -> ChannelCapabilities {
        ChannelCapabilities {
            live_progress: true,
            interactive_buttons: true,
            thread_context: true,
            attachments: true,
        }
    }

    async fn start(
        &self,
        runtime: ChannelRuntimeContext,
        cancel: AbortSignal,
    ) -> std::result::Result<(), PluginError> {
        // 1. Best-effort startup 7-day attachment staging GC.
        let gc_store = self.attachments.clone();
        let now_ms = current_unix_ms();
        let _ = tokio::task::spawn_blocking(move || gc_store.gc_expired(now_ms)).await;

        if cancel.is_aborted() {
            self.outbound.close_all_active_streaming_cards().await;
            return Ok(());
        }

        // 2. Best-effort bounded pre-warm of `bot_open_id` (non-fatal if offline at boot).
        tokio::select! {
            _ = cancel.wait() => {
                self.outbound.close_all_active_streaming_cards().await;
                return Ok(());
            }
            _ = tokio::time::timeout(STARTUP_BOT_INFO_TIMEOUT, self.auth.bot_open_id()) => {}
        }

        if cancel.is_aborted() {
            self.outbound.close_all_active_streaming_cards().await;
            return Ok(());
        }

        // 3. Periodic 24-hour attachment staging GC (Spec §5.6); torn down cleanly on exit.
        let periodic_gc_store = self.attachments.clone();
        let gc_cancel = cancel.clone();
        let gc_task = tokio::spawn(async move {
            let mut interval = tokio::time::interval_at(
                tokio::time::Instant::now() + ATTACHMENT_GC_INTERVAL,
                ATTACHMENT_GC_INTERVAL,
            );
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = gc_cancel.wait() => break,
                    _ = interval.tick() => {
                        let store = periodic_gc_store.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            store.gc_expired(current_unix_ms())
                        })
                        .await;
                    }
                }
            }
        });

        // 4. Run the persistent Feishu outbound WebSocket long-connection loop until cancelled.
        let inbound = self.inbound.clone();
        let ws_result = run_feishu_ws_loop(self.auth.clone(), cancel, move |frame| {
            let inbound = inbound.clone();
            let runtime = runtime.clone();
            async move {
                inbound
                    .handle_ws_data_frame(&frame.frame_type, &frame.payload, &runtime)
                    .await
            }
        })
        .await;

        gc_task.abort();
        let _ = gc_task.await;
        self.outbound.close_all_active_streaming_cards().await;
        ws_result
    }

    async fn deliver(
        &self,
        item: OutboundDelivery,
        signal: AbortSignal,
    ) -> std::result::Result<OutboundReceipt, ChannelDeliveryError> {
        self.outbound.deliver(item, signal).await
    }

    async fn update_live_progress(
        &self,
        target: &LiveProgressTarget,
        snapshot: &RunProgressView,
        signal: AbortSignal,
    ) -> std::result::Result<(), ChannelDeliveryError> {
        self.outbound
            .update_live_progress(target, snapshot, signal)
            .await
    }

    async fn read_thread_context(
        &self,
        thread: &ThreadKey,
        limit: usize,
        signal: AbortSignal,
    ) -> std::result::Result<Vec<ThreadContextMessage>, ChannelDeliveryError> {
        thread_context::fetch_thread_context(&self.auth, thread, limit, signal).await
    }
}

fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::extract::State;
    use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use pi_plugin::channel::{
        ChannelCapabilities, ChannelPlugin, ChannelRuntimeContext, InboundEnvelope, InboundKind,
        InboxAdmitError, InboxReceipt, InboxSink,
    };
    use pi_plugin::{AbortHandle, PrepareContext};
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio::sync::{Mutex, Notify};
    use uuid::Uuid;

    use super::*;
    use crate::ws_proto::{
        FRAME_METHOD_DATA, HEADER_MESSAGE_ID, HEADER_SEQ, HEADER_SUM, HEADER_TYPE,
        MESSAGE_TYPE_EVENT, Pbbp2Frame, Pbbp2Header,
    };

    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("pi-feishu-plugin-{label}-{}", Uuid::now_v7()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct TestInbox {
        envelopes: Mutex<Vec<InboundEnvelope>>,
        notify: Notify,
    }

    impl InboxSink for TestInbox {
        fn admit<'life0, 'async_trait>(
            &'life0 self,
            envelope: InboundEnvelope,
        ) -> Pin<
            Box<dyn Future<Output = Result<InboxReceipt, InboxAdmitError>> + Send + 'async_trait>,
        >
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                self.envelopes.lock().await.push(envelope);
                self.notify.notify_waiters();
                Ok(InboxReceipt::accepted("rcpt-plugin-test"))
            })
        }
    }

    #[derive(Clone, Default)]
    struct MockPluginServerState {
        bot_info_hits: Arc<AtomicUsize>,
        ws_url: Arc<Mutex<String>>,
    }

    async fn spawn_mock_plugin_server(state: MockPluginServerState) -> String {
        let app = Router::new()
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "code": 0,
                            "msg": "ok",
                            "tenant_access_token": "t-plugin-tok",
                            "expire": 7200
                        })),
                    )
                }),
            )
            .route(
                "/open-apis/bot/v3/info",
                get(|State(state): State<MockPluginServerState>| async move {
                    state.bot_info_hits.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::OK,
                        Json(json!({
                            "code": 0,
                            "msg": "ok",
                            "bot": { "open_id": "ou_plugin_bot_1" }
                        })),
                    )
                }),
            )
            .route(
                "/callback/ws/endpoint",
                post(|State(state): State<MockPluginServerState>| async move {
                    let ws_url = state.ws_url.lock().await.clone();
                    (
                        StatusCode::OK,
                        Json(json!({
                            "code": 0,
                            "msg": "ok",
                            "data": {
                                "URL": ws_url,
                                "ClientConfig": {
                                    "ReconnectCount": 1,
                                    "ReconnectInterval": 1,
                                    "ReconnectNonce": 0,
                                    "PingInterval": 60
                                }
                            }
                        })),
                    )
                }),
            )
            .route(
                "/ws",
                get(|ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(|mut socket: WebSocket| async move {
                        let event_payload = serde_json::to_vec(&json!({
                            "schema": "2.0",
                            "header": {
                                "event_id": "ev_plugin_boot_1",
                                "event_type": "im.message.receive_v1",
                                "create_time": "1730000010000"
                            },
                            "event": {
                                "sender": {
                                    "sender_type": "user",
                                    "sender_id": { "open_id": "ou_owner_boot" }
                                },
                                "message": {
                                    "message_id": "om_boot_1",
                                    "chat_id": "oc_p2p_boot",
                                    "chat_type": "p2p",
                                    "message_type": "text",
                                    "content": "{\"text\":\"hello from ws\"}"
                                }
                            }
                        }))
                        .unwrap();

                        let frame = Pbbp2Frame {
                            seq_id: 1,
                            log_id: 1,
                            service: 1,
                            method: FRAME_METHOD_DATA,
                            headers: vec![
                                Pbbp2Header {
                                    key: HEADER_TYPE.to_owned(),
                                    value: MESSAGE_TYPE_EVENT.to_owned(),
                                },
                                Pbbp2Header {
                                    key: HEADER_MESSAGE_ID.to_owned(),
                                    value: "m_boot_1".to_owned(),
                                },
                                Pbbp2Header {
                                    key: HEADER_SUM.to_owned(),
                                    value: "1".to_owned(),
                                },
                                Pbbp2Header {
                                    key: HEADER_SEQ.to_owned(),
                                    value: "0".to_owned(),
                                },
                            ],
                            payload: event_payload,
                            ..Pbbp2Frame::default()
                        };
                        let _ = socket
                            .send(AxumWsMessage::Binary(frame.encode().into()))
                            .await;
                        while let Some(Ok(msg)) = socket.recv().await {
                            if matches!(msg, AxumWsMessage::Close(_)) {
                                break;
                            }
                        }
                    })
                    .into_response()
                }),
            )
            .with_state(state.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        *state.ws_url.lock().await = format!("ws://{addr}/ws?service_id=1");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn feishu_channel_plugin_prepare_capabilities_startup_gc_and_ws_loop() {
        let ctx = PrepareContext::default();

        // 1. Disabled options -> Ok(None).
        let disabled = FeishuOptions {
            enabled: false,
            ..FeishuOptions::default()
        };
        assert!(
            FeishuChannelPlugin::prepare(&ctx, disabled)
                .expect("disabled prepare succeeds")
                .is_none()
        );

        // 2. Invalid enabled options -> Err(InvalidOptions).
        assert!(FeishuChannelPlugin::prepare(&ctx, FeishuOptions::default()).is_err());

        // 3. Valid options -> Ok(Some(plugin)) with full capabilities, startup GC, bot_open_id pre-warm, and WS dispatch.
        let server_state = MockPluginServerState::default();
        let base_url = spawn_mock_plugin_server(server_state.clone()).await;
        let tmp = TempTestDir::new("lifecycle");
        let att_dir = tmp.path().join("attachments");
        fs::create_dir_all(&att_dir).unwrap();

        // Plant an expired staged directory (retention_days=0) to prove start() actually runs GC.
        let expired_dir = att_dir.join("om_expired");
        fs::create_dir_all(&expired_dir).unwrap();
        fs::write(expired_dir.join("img.png"), b"png").unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;

        let options = FeishuOptions {
            channel_id: "  feishu  ".to_owned(),
            domain: base_url,
            app_id: "  cli_plugin_test  ".to_owned(),
            app_secret: Some("sec_plugin_test".to_owned()),
            attachment_dir: Some(att_dir.clone()),
            attachment_retention_days: 0,
            ..FeishuOptions::default()
        };

        let plugin = FeishuChannelPlugin::prepare(&ctx, options)
            .expect("valid prepare")
            .expect("enabled plugin");
        assert_eq!(plugin.id().as_str(), FEISHU_PLUGIN_ID);
        assert_eq!(plugin.channel_id(), FEISHU_CHANNEL_ID);
        assert_eq!(plugin.auth.app_id(), "cli_plugin_test");
        assert_eq!(
            plugin.capabilities(),
            ChannelCapabilities {
                live_progress: true,
                interactive_buttons: true,
                thread_context: true,
                attachments: true,
            }
        );

        assert!(expired_dir.exists());

        let inbox = Arc::new(TestInbox::default());
        let runtime = ChannelRuntimeContext::new(inbox.clone());
        let (abort, cancel) = AbortHandle::new();

        let plugin = Arc::new(plugin);
        let run_plugin = Arc::clone(&plugin);
        let handle = tokio::spawn(async move { run_plugin.start(runtime, cancel).await });

        // Wait until WS inbound event arrives in Inbox.
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if !inbox.envelopes.lock().await.is_empty() {
                    break;
                }
                inbox.notify.notified().await;
            }
        })
        .await
        .expect("WS inbound event should reach InboxSink");

        assert!(
            !expired_dir.exists(),
            "start() must run attachment retention GC on boot"
        );
        assert_eq!(
            server_state.bot_info_hits.load(Ordering::SeqCst),
            1,
            "start() must pre-warm bot_open_id"
        );
        let admitted = inbox.envelopes.lock().await.clone();
        assert_eq!(admitted.len(), 1);
        assert!(matches!(
            &admitted[0].kind,
            InboundKind::Prompt { text, .. } if text == "hello from ws"
        ));

        abort.abort();
        tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .expect("start() should exit promptly on cancel")
            .expect("start task join")
            .expect("start() clean exit");
    }
}
