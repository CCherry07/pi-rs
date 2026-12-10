use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use pi_plugin::channel::{
    ChannelCapabilities, ChannelDeliveryError, ChannelPlugin, ChannelPrincipal,
    ChannelRuntimeContext, InboundAttachment, InboundEnvelope, InboundKind, InboxAdmitError,
    LiveProgressTarget, OutboundDelivery, OutboundReceipt, ReplyPolicy, RunProgressView,
    ThreadContextMessage, ThreadKey,
};
use pi_plugin::{AbortSignal, PluginError, PrepareContext, PrepareError, PrepareResult};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Notify;

use crate::DaemonError;

pub const LOCAL_WEBHOOK_CHANNEL_ID: &str = "local-webhook";
pub const MAX_WEBHOOK_CAPTURED_DELIVERIES: usize = 1_024;
pub const MAX_WEBHOOK_CAPTURED_PROGRESS: usize = 1_024;
pub const MAX_WEBHOOK_THREAD_HISTORY: usize = 256;
pub const MAX_WEBHOOK_TRACKED_THREADS: usize = 256;

type DeliveryObserver = Arc<dyn Fn(&OutboundDelivery) + Send + Sync>;

/// Construction options for [`LocalWebhookChannelPlugin`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalWebhookOptions {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_channel_id")]
    pub channel_id: String,
    #[serde(default = "default_loopback_addr")]
    pub bind_addr: SocketAddr,
    pub bearer_secret: String,
    #[serde(default = "default_owner_principal")]
    pub owner_principal_id: String,
}

fn default_true() -> bool {
    true
}

fn default_channel_id() -> String {
    LOCAL_WEBHOOK_CHANNEL_ID.to_owned()
}

fn default_loopback_addr() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
}

fn default_owner_principal() -> String {
    "local-owner".to_owned()
}

impl LocalWebhookOptions {
    pub fn loopback(bearer_secret: impl Into<String>) -> Self {
        Self {
            enabled: true,
            channel_id: default_channel_id(),
            bind_addr: default_loopback_addr(),
            bearer_secret: bearer_secret.into(),
            owner_principal_id: default_owner_principal(),
        }
    }

    pub fn with_bind_addr(mut self, bind_addr: SocketAddr) -> Self {
        self.bind_addr = bind_addr;
        self
    }

    pub fn with_owner_principal_id(mut self, owner_principal_id: impl Into<String>) -> Self {
        self.owner_principal_id = owner_principal_id.into();
        self
    }

    pub fn validate(&self) -> Result<(), DaemonError> {
        if self.channel_id.trim().is_empty() {
            return Err(DaemonError::InvalidInput(
                "local-webhook channel_id must not be empty".to_owned(),
            ));
        }
        if self.enabled {
            if self.bearer_secret.trim().is_empty() {
                return Err(DaemonError::InvalidInput(
                    "local-webhook bearer_secret must not be empty".to_owned(),
                ));
            }
            if !self.bind_addr.ip().is_loopback() {
                return Err(DaemonError::InvalidInput(format!(
                    "local-webhook bind_addr must be a loopback IP (got {})",
                    self.bind_addr
                )));
            }
            if self.owner_principal_id.trim().is_empty() {
                return Err(DaemonError::InvalidInput(
                    "local-webhook owner_principal_id must not be empty".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// JSON request payload accepted by `POST /v1/inbox/{source}`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookInboundRequest {
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub sender: Option<ChannelPrincipal>,
    #[serde(default)]
    pub sender_id: Option<String>,
    #[serde(default)]
    pub kind: Option<InboundKind>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub coalesce_key: Option<String>,
    #[serde(default)]
    pub workspace_hint: Option<String>,
    #[serde(default)]
    pub reply_policy: Option<ReplyPolicy>,
    #[serde(default)]
    pub attachments: Vec<InboundAttachment>,
    #[serde(default)]
    pub dedupe_key: Option<String>,
    #[serde(default)]
    pub debounce_ms: Option<u64>,
    #[serde(default)]
    pub external_message_id: Option<String>,
    #[serde(default)]
    pub received_at_ms: Option<i64>,
}

/// Built-in loopback reference [`ChannelPlugin`] serving `POST /v1/inbox/{source}` with
/// Bearer authentication and capturing outbound deliveries in memory and optional callbacks.
#[derive(Clone)]
pub struct LocalWebhookChannelPlugin {
    options: LocalWebhookOptions,
    bound_addr: Arc<Mutex<Option<SocketAddr>>>,
    listening_notify: Arc<Notify>,
    deliveries: Arc<Mutex<VecDeque<OutboundDelivery>>>,
    progress_updates: Arc<Mutex<VecDeque<(LiveProgressTarget, RunProgressView)>>>,
    thread_history: Arc<Mutex<BTreeMap<ThreadKey, VecDeque<ThreadContextMessage>>>>,
    observer: Option<DeliveryObserver>,
}

impl LocalWebhookChannelPlugin {
    pub fn new(mut options: LocalWebhookOptions) -> Result<Self, DaemonError> {
        options.validate()?;
        options.channel_id = options.channel_id.trim().to_owned();
        options.owner_principal_id = options.owner_principal_id.trim().to_owned();
        Ok(Self {
            options,
            bound_addr: Arc::new(Mutex::new(None)),
            listening_notify: Arc::new(Notify::new()),
            deliveries: Arc::new(Mutex::new(VecDeque::new())),
            progress_updates: Arc::new(Mutex::new(VecDeque::new())),
            thread_history: Arc::new(Mutex::new(BTreeMap::new())),
            observer: None,
        })
    }

    pub fn with_delivery_callback(
        mut self,
        callback: impl Fn(&OutboundDelivery) + Send + Sync + 'static,
    ) -> Self {
        self.observer = Some(Arc::new(callback));
        self
    }

    pub fn local_addr(&self) -> Option<SocketAddr> {
        *self
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub async fn wait_until_listening(&self) -> SocketAddr {
        loop {
            let notified = self.listening_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(addr) = self.local_addr() {
                return addr;
            }
            notified.await;
        }
    }

    pub fn deliveries(&self) -> Vec<OutboundDelivery> {
        self.deliveries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    pub fn clear_deliveries(&self) {
        self.deliveries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub fn progress_updates(&self) -> Vec<(LiveProgressTarget, RunProgressView)> {
        self.progress_updates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    pub fn seed_thread_context(&self, thread: ThreadKey, messages: Vec<ThreadContextMessage>) {
        let mut history = self
            .thread_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        history.remove(&thread);
        for msg in messages {
            push_thread_history_message(&mut history, thread.clone(), msg);
        }
    }
}

struct BoundAddrResetGuard {
    bound_addr: Arc<Mutex<Option<SocketAddr>>>,
}

impl Drop for BoundAddrResetGuard {
    fn drop(&mut self) {
        *self
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

#[derive(Clone)]
struct WebhookServerState {
    channel_id: String,
    bearer_secret: String,
    owner_principal_id: String,
    runtime: ChannelRuntimeContext,
    thread_history: Arc<Mutex<BTreeMap<ThreadKey, VecDeque<ThreadContextMessage>>>>,
}

#[pi_plugin::channel_plugin]
impl ChannelPlugin for LocalWebhookChannelPlugin {
    type Options = LocalWebhookOptions;

    fn prepare(_context: &PrepareContext, options: Self::Options) -> PrepareResult<Option<Self>> {
        if !options.enabled {
            return Ok(None);
        }
        Self::new(options)
            .map(Some)
            .map_err(|err| PrepareError::InvalidOptions(err.to_string()))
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
        if !self.options.enabled {
            return Ok(());
        }
        let listener = TcpListener::bind(self.options.bind_addr)
            .await
            .map_err(|error| {
                PluginError::Failure(format!(
                    "failed to bind local-webhook on {}: {error}",
                    self.options.bind_addr
                ))
            })?;
        let actual_addr = listener
            .local_addr()
            .map_err(|error| PluginError::Failure(error.to_string()))?;

        let _reset_guard = BoundAddrResetGuard {
            bound_addr: Arc::clone(&self.bound_addr),
        };
        *self
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(actual_addr);
        self.listening_notify.notify_waiters();

        let state = WebhookServerState {
            channel_id: self.options.channel_id.clone(),
            bearer_secret: self.options.bearer_secret.clone(),
            owner_principal_id: self.options.owner_principal_id.clone(),
            runtime,
            thread_history: Arc::clone(&self.thread_history),
        };

        let router = Router::new()
            .route("/v1/inbox/{source}", post(handle_inbox_post))
            .with_state(state);

        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                cancel.wait().await;
            })
            .await
            .map_err(|error| {
                PluginError::Failure(format!("local-webhook HTTP server error: {error}"))
            })
    }

    async fn deliver(
        &self,
        item: OutboundDelivery,
        signal: AbortSignal,
    ) -> std::result::Result<OutboundReceipt, ChannelDeliveryError> {
        if signal.is_aborted() {
            return Err(ChannelDeliveryError::Aborted);
        }

        let seq = {
            let mut guard = self
                .deliveries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            push_bounded(&mut guard, item.clone(), MAX_WEBHOOK_CAPTURED_DELIVERIES);
            guard.len()
        };

        let external_message_id = format!("{}:out-{seq}", self.options.channel_id);
        let now_ms = pi_utils::time::unix_timestamp_ms();

        {
            let mut history = self
                .thread_history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            push_thread_history_message(
                &mut history,
                item.target.clone(),
                ThreadContextMessage {
                    external_message_id: external_message_id.clone(),
                    sender: ChannelPrincipal::new("pi-daemon").with_display_name("Pi"),
                    text: item.body.clone(),
                    timestamp_ms: Some(now_ms),
                },
            );
        }

        if let Some(ref observer) = self.observer {
            observer(&item);
        }

        Ok(OutboundReceipt {
            external_message_id: Some(external_message_id),
            delivered_at_ms: Some(now_ms),
        })
    }

    async fn update_live_progress(
        &self,
        target: &LiveProgressTarget,
        snapshot: &RunProgressView,
        signal: AbortSignal,
    ) -> std::result::Result<(), ChannelDeliveryError> {
        if signal.is_aborted() {
            return Err(ChannelDeliveryError::Aborted);
        }
        let mut guard = self
            .progress_updates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        push_bounded(
            &mut guard,
            (target.clone(), snapshot.clone()),
            MAX_WEBHOOK_CAPTURED_PROGRESS,
        );
        Ok(())
    }

    async fn read_thread_context(
        &self,
        thread: &ThreadKey,
        limit: usize,
        signal: AbortSignal,
    ) -> std::result::Result<Vec<ThreadContextMessage>, ChannelDeliveryError> {
        if signal.is_aborted() {
            return Err(ChannelDeliveryError::Aborted);
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        let history = self
            .thread_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entries) = history.get(thread) else {
            return Ok(Vec::new());
        };
        let start = entries.len().saturating_sub(limit);
        Ok(entries.iter().skip(start).cloned().collect())
    }
}

async fn handle_inbox_post(
    State(state): State<WebhookServerState>,
    Path(source): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<WebhookInboundRequest>,
) -> Response {
    let Some(token) = extract_bearer_token(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing or malformed Authorization Bearer header" })),
        )
            .into_response();
    };
    if !constant_time_eq(token.as_bytes(), state.bearer_secret.as_bytes()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid bearer secret" })),
        )
            .into_response();
    }

    let source_trimmed = source.trim();
    if source_trimmed.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "inbox source path segment must not be empty" })),
        )
            .into_response();
    }

    let conversation_id = payload
        .conversation_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| source_trimmed.to_owned());
    let thread_id = payload
        .thread_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let thread = ThreadKey {
        channel_id: state.channel_id.clone(),
        conversation_id,
        thread_id,
    };

    let sender = match payload.sender {
        Some(principal) => principal,
        None => {
            let sender_id = payload
                .sender_id
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| state.owner_principal_id.clone());
            ChannelPrincipal::new(sender_id).with_verified_owner(true)
        }
    };

    let kind = if let Some(explicit_kind) = payload.kind {
        explicit_kind
    } else if let Some(text) = payload.text {
        InboundKind::Prompt {
            text,
            attachments: payload.attachments,
            workspace_hint: payload.workspace_hint,
            reply_policy: payload.reply_policy.unwrap_or(ReplyPolicy::Conversational),
        }
    } else if payload.title.is_some() || payload.body.is_some() {
        InboundKind::Alert {
            title: payload
                .title
                .unwrap_or_else(|| format!("Webhook alert ({})", thread.conversation_id)),
            body: payload.body.unwrap_or_default(),
            coalesce_key: payload.coalesce_key,
            workspace_hint: payload.workspace_hint,
        }
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "webhook payload must specify `kind`, `text`, or alert `title`/`body`" })),
        )
            .into_response();
    };

    let mut envelope = InboundEnvelope::new(thread.clone(), sender.clone(), kind);
    if let Some(dedupe_key) = payload.dedupe_key {
        envelope = envelope.with_dedupe_key(dedupe_key);
    }
    if let Some(debounce_ms) = payload.debounce_ms {
        envelope = envelope.with_debounce_ms(debounce_ms);
    }
    if let Some(external_message_id) = payload.external_message_id {
        envelope = envelope.with_external_message_id(external_message_id);
    }
    if let Some(received_at_ms) = payload.received_at_ms {
        envelope = envelope.with_received_at_ms(received_at_ms);
    }

    let pending_prompt_record = match envelope.kind {
        InboundKind::Prompt { ref text, .. } => {
            let msg_id = envelope
                .external_message_id
                .clone()
                .unwrap_or_else(|| format!("in-{}", pi_utils::time::unix_timestamp_ms()));
            let ts = envelope
                .received_at_ms
                .unwrap_or_else(pi_utils::time::unix_timestamp_ms);
            Some((
                thread,
                ThreadContextMessage {
                    external_message_id: msg_id,
                    sender,
                    text: text.clone(),
                    timestamp_ms: Some(ts),
                },
            ))
        }
        _ => None,
    };

    match state.runtime.admit(envelope).await {
        Ok(receipt) => {
            if !receipt.ignored
                && !receipt.deduplicated
                && let Some((thread_key, message)) = pending_prompt_record
            {
                let mut history = state
                    .thread_history
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                push_thread_history_message(&mut history, thread_key, message);
            }
            (StatusCode::ACCEPTED, Json(receipt)).into_response()
        }
        Err(InboxAdmitError::Rejected(message)) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
        }
        Err(InboxAdmitError::Storage(message)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": message })),
        )
            .into_response(),
    }
}

fn push_bounded<T>(buf: &mut VecDeque<T>, item: T, capacity: usize) {
    if capacity == 0 {
        return;
    }
    if buf.len() >= capacity {
        buf.pop_front();
    }
    buf.push_back(item);
}

fn push_thread_history_message(
    history: &mut BTreeMap<ThreadKey, VecDeque<ThreadContextMessage>>,
    thread: ThreadKey,
    message: ThreadContextMessage,
) {
    if !history.contains_key(&thread)
        && history.len() >= MAX_WEBHOOK_TRACKED_THREADS
        && let Some(oldest_key) = history.keys().next().cloned()
    {
        history.remove(&oldest_key);
    }
    let queue = history.entry(thread).or_default();
    push_bounded(queue, message, MAX_WEBHOOK_THREAD_HISTORY);
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, rest) = raw.split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    (!token.is_empty()).then_some(token)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = left.len() ^ right.len();
    let max_len = left.len().max(right.len());
    for idx in 0..max_len {
        let a = left.get(idx).copied().unwrap_or(0);
        let b = right.get(idx).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use pi_plugin::channel::{
        ChannelPluginDriver, ChannelRuntimeContext, InboundKind, InboxReceipt, OutboundLevel,
        ThreadKey,
    };
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use super::*;
    use crate::{
        DaemonStore, DurableInbox, DurableOutbox, OutboxDispatcher, OutboxEnqueueRequest,
        PairingService, PrivateDaemonDir, RunOutboxContext,
    };

    async fn send_http_post(
        addr: SocketAddr,
        path: &str,
        bearer: Option<&str>,
        body: &serde_json::Value,
    ) -> (u16, String) {
        let payload = serde_json::to_vec(body).expect("serialize request body");
        let auth_header = match bearer {
            Some(token) => format!("Authorization: Bearer {token}\r\n"),
            None => String::new(),
        };
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n{auth_header}Content-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );

        let mut stream = TcpStream::connect(addr).await.expect("connect loopback");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write headers");
        stream.write_all(&payload).await.expect("write body");
        stream.flush().await.expect("flush request");

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .await
            .expect("read http response");
        let text = String::from_utf8_lossy(&raw);
        let (head, resp_body) = text
            .split_once("\r\n\r\n")
            .expect("HTTP response header/body separator");
        let status_line = head.lines().next().expect("HTTP status line");
        let code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("HTTP status code")
            .parse()
            .expect("parse u16 status code");
        (code, resp_body.to_owned())
    }

    #[tokio::test]
    async fn local_webhook_channel_authenticates_bearer_and_roundtrips_through_channel_driver() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let inbox = DurableInbox::new(store.clone(), pairing.clone());
        let outbox = DurableOutbox::new(store, pairing.clone());
        let dispatcher = OutboxDispatcher::new(outbox.clone());

        // Non-loopback bind address is rejected upfront.
        let public_bind_err = LocalWebhookChannelPlugin::new(
            LocalWebhookOptions::loopback("secret").with_bind_addr("0.0.0.0:9988".parse().unwrap()),
        );
        assert!(
            matches!(public_bind_err, Err(DaemonError::InvalidInput(_))),
            "non-loopback bind_addr must be rejected"
        );

        let t0 = pi_utils::time::unix_timestamp_ms();
        let webhook_thread = ThreadKey::new(LOCAL_WEBHOOK_CHANNEL_ID, "ci-pipeline");
        pairing
            .bind_owner(
                LOCAL_WEBHOOK_CHANNEL_ID,
                "local-owner",
                &webhook_thread,
                true,
                t0,
            )
            .expect("bind local-webhook owner");

        let callback_captured = Arc::new(Mutex::new(Vec::new()));
        let plugin = Arc::new(
            LocalWebhookChannelPlugin::new(LocalWebhookOptions::loopback(
                "super-secret-bearer-token",
            ))
            .expect("construct local-webhook")
            .with_delivery_callback({
                let sink = Arc::clone(&callback_captured);
                move |delivery| {
                    sink.lock().unwrap().push(delivery.clone());
                }
            }),
        );

        let driver = ChannelPluginDriver::new(vec![plugin.clone()]).expect("build channel driver");
        driver
            .start_all(ChannelRuntimeContext::new(Arc::new(inbox.clone())))
            .await;

        let addr = tokio::time::timeout(Duration::from_secs(2), plugin.wait_until_listening())
            .await
            .expect("local-webhook must start listening");

        // 1. Missing and wrong Bearer tokens are rejected with 401 Unauthorized.
        let (no_auth_status, _) = send_http_post(
            addr,
            "/v1/inbox/ci-pipeline",
            None,
            &json!({ "title": "Unauthorized", "body": "should be rejected" }),
        )
        .await;
        assert_eq!(no_auth_status, 401);

        let (wrong_auth_status, _) = send_http_post(
            addr,
            "/v1/inbox/ci-pipeline",
            Some("wrong-token"),
            &json!({ "title": "Wrong token", "body": "should be rejected" }),
        )
        .await;
        assert_eq!(wrong_auth_status, 401);
        assert_eq!(
            inbox
                .claim_next_ready(pi_utils::time::unix_timestamp_ms(), 4)
                .expect("claim after unauthorized"),
            None
        );

        // 2. Valid Bearer token admits inbound event into DurableInbox and returns receipt.
        let (ok_status, resp_json) = send_http_post(
            addr,
            "/v1/inbox/ci-pipeline",
            Some("super-secret-bearer-token"),
            &json!({
                "text": "Investigate failed deploy #812",
                "dedupeKey": "deploy-812",
                "externalMessageId": "wh-msg-812"
            }),
        )
        .await;
        assert!(
            ok_status == 200 || ok_status == 202,
            "expected 200/202, got {ok_status}: {resp_json}"
        );
        let receipt: InboxReceipt = serde_json::from_str(&resp_json).expect("decode InboxReceipt");
        assert!(!receipt.receipt_id.is_empty());
        assert!(!receipt.ignored);

        let now_ms = pi_utils::time::unix_timestamp_ms();
        let claim = inbox
            .claim_next_ready(now_ms, 4)
            .expect("claim admitted webhook event")
            .expect("claim must exist");
        assert_eq!(claim.thread, webhook_thread);
        assert!(matches!(
            claim.envelopes[0].kind,
            InboundKind::Prompt { ref text, .. } if text == "Investigate failed deploy #812"
        ));

        // 3. Round-trip outbound delivery through Outbox -> OutboxDispatcher -> ChannelPluginDriver -> LocalWebhookChannelPlugin.
        let run_ctx = RunOutboxContext::from_claim(&claim);
        outbox
            .finalize_run_output(
                &run_ctx,
                Some("Root cause: missing DB migration 042 on staging."),
                now_ms + 10,
            )
            .expect("finalize conversational webhook reply");
        outbox
            .enqueue(
                OutboxEnqueueRequest::to_default_owner(
                    OutboundLevel::Urgent,
                    "Rollback recommended for deploy #812.",
                )
                .with_title("Deploy #812 Triage"),
                now_ms + 20,
            )
            .expect("enqueue urgent follow-up");

        let report = dispatcher
            .dispatch_due(&driver, now_ms + 20)
            .await
            .expect("dispatch webhook outbox");
        assert_eq!(report.delivered, 2);

        let captured = plugin.deliveries();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0].target, webhook_thread);
        assert_eq!(captured[0].level, OutboundLevel::DirectReply);
        assert_eq!(
            captured[0].body,
            "Root cause: missing DB migration 042 on staging."
        );
        assert_eq!(captured[1].level, OutboundLevel::Urgent);
        assert_eq!(captured[1].body, "Rollback recommended for deploy #812.");
        assert_eq!(callback_captured.lock().unwrap().len(), 2);

        inbox
            .complete_claim(&claim.claim_id, now_ms + 30)
            .expect("complete claim");
        driver.shutdown(Duration::from_secs(2)).await;
        assert_eq!(
            plugin.local_addr(),
            None,
            "bound_addr must reset after graceful shutdown"
        );
    }

    #[tokio::test]
    async fn webhook_excludes_dropped_and_deduplicated_prompts_from_thread_history_and_bounds_buffers()
     {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let inbox = DurableInbox::new(store, pairing.clone());

        let webhook_thread = ThreadKey::new(LOCAL_WEBHOOK_CHANNEL_ID, "ci-pipeline");
        pairing
            .bind_owner(
                LOCAL_WEBHOOK_CHANNEL_ID,
                "local-owner",
                &webhook_thread,
                true,
                pi_utils::time::unix_timestamp_ms(),
            )
            .expect("bind owner");

        let plugin = Arc::new(
            LocalWebhookChannelPlugin::new(LocalWebhookOptions::loopback("secret-xyz"))
                .expect("construct plugin"),
        );
        let driver = ChannelPluginDriver::new(vec![plugin.clone()]).expect("build driver");
        driver
            .start_all(ChannelRuntimeContext::new(Arc::new(inbox)))
            .await;
        let addr = tokio::time::timeout(Duration::from_secs(2), plugin.wait_until_listening())
            .await
            .expect("listening");

        // 1. Unallowlisted non-owner prompt is dropped by `DurableInbox` (`ignored: true`)
        //    and MUST NOT pollute `thread_history`.
        let (drop_status, drop_body) = send_http_post(
            addr,
            "/v1/inbox/ci-pipeline",
            Some("secret-xyz"),
            &json!({
                "senderId": "unpaired-mallory",
                "text": "spoofed non-owner message"
            }),
        )
        .await;
        assert_eq!(drop_status, 202);
        let drop_receipt: InboxReceipt = serde_json::from_str(&drop_body).unwrap();
        assert!(drop_receipt.ignored);

        let (_abort, signal) = pi_plugin::AbortHandle::new();
        let history_after_drop = driver
            .read_thread_context(&webhook_thread, 50, signal.clone())
            .await
            .expect("read thread history after dropped prompt");
        assert!(
            history_after_drop.is_empty(),
            "dropped prompts must not be recorded in thread_history, got: {history_after_drop:?}"
        );

        // 2. Duplicate prompt with same `dedupeKey` (`deduplicated: true`) MUST NOT be recorded twice.
        for _ in 0..2 {
            let (status, _) = send_http_post(
                addr,
                "/v1/inbox/ci-pipeline",
                Some("secret-xyz"),
                &json!({
                    "text": "once-only prompt",
                    "dedupeKey": "dedupe-key-1"
                }),
            )
            .await;
            assert_eq!(status, 202);
        }
        let history_after_dup = driver
            .read_thread_context(&webhook_thread, 50, signal)
            .await
            .expect("read thread history after duplicate prompt");
        assert_eq!(
            history_after_dup.len(),
            1,
            "deduplicated prompt replay must not duplicate thread_history entries"
        );

        // 3. Thread history ring buffer caps at `MAX_WEBHOOK_THREAD_HISTORY`, evicting oldest first.
        let mut overflow = Vec::with_capacity(MAX_WEBHOOK_THREAD_HISTORY + 10);
        for idx in 0..(MAX_WEBHOOK_THREAD_HISTORY + 10) {
            overflow.push(ThreadContextMessage {
                external_message_id: format!("seed-{idx}"),
                sender: ChannelPrincipal::new("local-owner"),
                text: format!("msg-{idx}"),
                timestamp_ms: Some(idx as i64),
            });
        }
        plugin.seed_thread_context(webhook_thread.clone(), overflow);
        let (_abort2, signal2) = pi_plugin::AbortHandle::new();
        let bounded = driver
            .read_thread_context(&webhook_thread, MAX_WEBHOOK_THREAD_HISTORY + 50, signal2)
            .await
            .expect("read bounded thread context");
        assert_eq!(bounded.len(), MAX_WEBHOOK_THREAD_HISTORY);
        assert_eq!(bounded[0].external_message_id, "seed-10");

        driver.shutdown(Duration::from_secs(2)).await;
    }
}
