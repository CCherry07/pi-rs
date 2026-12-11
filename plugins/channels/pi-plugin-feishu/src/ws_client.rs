#![allow(dead_code)]

use std::collections::hash_map::RandomState;
use std::future::Future;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures::{SinkExt, StreamExt};
use pi_plugin::{AbortSignal, PluginError};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use url::Url;

use crate::auth::{FeishuApiError, FeishuAuthClient, parse_retry_after_ms};
use crate::ws_proto::{
    FRAME_METHOD_CONTROL, FRAME_METHOD_DATA, FragmentAssembler, HEADER_BIZ_RT, HEADER_MESSAGE_ID,
    HEADER_SEQ, HEADER_SUM, HEADER_TRACE_ID, HEADER_TYPE, MESSAGE_TYPE_CARD, MESSAGE_TYPE_EVENT,
    MESSAGE_TYPE_PING, MESSAGE_TYPE_PONG, Pbbp2Frame, Pbbp2Header,
};

const DEFAULT_RECONNECT_COUNT: i32 = -1;
const DEFAULT_RECONNECT_INTERVAL_SECS: f64 = 120.0;
const DEFAULT_RECONNECT_NONCE_SECS: f64 = 30.0;
const DEFAULT_PING_INTERVAL_SECS: f64 = 120.0;
const INITIAL_HANDSHAKE_RETRY_SECS: f64 = 5.0;
const MIN_PING_INTERVAL_SECS: f64 = 0.05;
const MAX_CONFIG_INTERVAL_SECS: f64 = 3_600.0;
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
const CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
const OUTBOUND_QUEUE_CAPACITY: usize = 256;
const MAX_IN_FLIGHT_HANDLERS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WsDataFrame {
    pub frame_type: String,
    pub message_id: Option<String>,
    pub trace_id: Option<String>,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WsDataDispatchOutcome {
    pub code: i32,
    pub data_json: Option<Value>,
}

impl WsDataDispatchOutcome {
    pub(crate) fn ok() -> Self {
        Self {
            code: 200,
            data_json: None,
        }
    }

    pub(crate) fn ok_with_data(data: Value) -> Self {
        Self {
            code: 200,
            data_json: Some(data),
        }
    }

    pub(crate) fn error(code: i32) -> Self {
        Self {
            code,
            data_json: None,
        }
    }
}

#[derive(Debug, Clone)]
struct WsClientConfig {
    reconnect_count: i32,
    reconnect_interval_secs: f64,
    reconnect_nonce_secs: f64,
    ping_interval_secs: f64,
}

impl Default for WsClientConfig {
    fn default() -> Self {
        Self {
            reconnect_count: DEFAULT_RECONNECT_COUNT,
            reconnect_interval_secs: DEFAULT_RECONNECT_INTERVAL_SECS,
            reconnect_nonce_secs: DEFAULT_RECONNECT_NONCE_SECS,
            ping_interval_secs: DEFAULT_PING_INTERVAL_SECS,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
struct WsClientConfigPatch {
    #[serde(rename = "ReconnectCount")]
    reconnect_count: Option<i32>,
    #[serde(rename = "ReconnectInterval")]
    reconnect_interval_secs: Option<f64>,
    #[serde(rename = "ReconnectNonce")]
    reconnect_nonce_secs: Option<f64>,
    #[serde(rename = "PingInterval")]
    ping_interval_secs: Option<f64>,
}

impl WsClientConfig {
    fn apply_patch(&mut self, patch: &WsClientConfigPatch) {
        if let Some(count) = patch.reconnect_count {
            self.reconnect_count = count;
        }
        if let Some(interval) = patch.reconnect_interval_secs
            && interval.is_finite()
            && interval >= 0.0
        {
            self.reconnect_interval_secs = interval;
        }
        if let Some(nonce) = patch.reconnect_nonce_secs
            && nonce.is_finite()
            && nonce >= 0.0
        {
            self.reconnect_nonce_secs = nonce;
        }
        if let Some(ping) = patch.ping_interval_secs
            && ping.is_finite()
            && ping > 0.0
        {
            self.ping_interval_secs = ping;
        }
    }

    fn ping_interval(&self) -> Duration {
        let secs = if self.ping_interval_secs.is_finite() && self.ping_interval_secs > 0.0 {
            self.ping_interval_secs
                .clamp(MIN_PING_INTERVAL_SECS, MAX_CONFIG_INTERVAL_SECS)
        } else {
            DEFAULT_PING_INTERVAL_SECS
        };
        Duration::from_secs_f64(secs)
    }

    fn reconnect_delay(&self) -> Duration {
        let base_secs =
            if self.reconnect_interval_secs.is_finite() && self.reconnect_interval_secs >= 0.0 {
                self.reconnect_interval_secs.min(MAX_CONFIG_INTERVAL_SECS)
            } else {
                DEFAULT_RECONNECT_INTERVAL_SECS
            };
        let nonce_secs =
            if self.reconnect_nonce_secs.is_finite() && self.reconnect_nonce_secs >= 0.0 {
                self.reconnect_nonce_secs.min(MAX_CONFIG_INTERVAL_SECS)
            } else {
                DEFAULT_RECONNECT_NONCE_SECS
            };
        Duration::from_secs_f64(base_secs) + jitter_duration(Duration::from_secs_f64(nonce_secs))
    }
}

struct WsEndpoint {
    url: String,
    service_id: i32,
    client_config: Option<WsClientConfigPatch>,
}

enum SessionExit {
    Cancelled,
    Reconnect,
}

/// Runs the Feishu outbound WebSocket long-connection loop until `cancel` is signalled.
pub(crate) async fn run_feishu_ws_loop<H, Fut>(
    client: FeishuAuthClient,
    cancel: AbortSignal,
    handler: H,
) -> Result<(), PluginError>
where
    H: Fn(WsDataFrame) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = WsDataDispatchOutcome> + Send + 'static,
{
    let _ = rustls::crypto::ring::default_provider().install_default();
    let handler = Arc::new(handler);

    let mut config = WsClientConfig::default();
    let mut has_server_config = false;
    let mut consecutive_reconnects: u32 = 0;

    loop {
        if cancel.is_aborted() {
            return Ok(());
        }

        let endpoint = match fetch_ws_endpoint(&client, &cancel).await {
            Ok(endpoint) => endpoint,
            Err(FeishuApiError::Aborted) => return Ok(()),
            Err(error) => {
                consecutive_reconnects = consecutive_reconnects.saturating_add(1);
                if reconnect_limit_exceeded(&config, consecutive_reconnects) {
                    return Err(PluginError::Failure(error.to_string()));
                }
                let delay = if has_server_config {
                    config.reconnect_delay()
                } else {
                    Duration::from_secs_f64(INITIAL_HANDSHAKE_RETRY_SECS)
                };
                if sleep_or_cancel(delay, &cancel).await {
                    return Ok(());
                }
                continue;
            }
        };

        if let Some(ref patch) = endpoint.client_config {
            config.apply_patch(patch);
            has_server_config = true;
        }

        let ws_connect = tokio::select! {
            _ = cancel.wait() => return Ok(()),
            result = connect_async(&endpoint.url) => result,
        };

        let (ws_stream, _) = match ws_connect {
            Ok(pair) => pair,
            Err(error) => {
                consecutive_reconnects = consecutive_reconnects.saturating_add(1);
                if reconnect_limit_exceeded(&config, consecutive_reconnects) {
                    return Err(PluginError::Failure(format!(
                        "Feishu WebSocket connect failed: {}",
                        client.redact_text(&error.to_string(), None)
                    )));
                }
                if sleep_or_cancel(config.reconnect_delay(), &cancel).await {
                    return Ok(());
                }
                continue;
            }
        };

        consecutive_reconnects = 0;
        match run_ws_session(
            ws_stream,
            endpoint.service_id,
            &mut config,
            &cancel,
            &handler,
        )
        .await
        {
            SessionExit::Cancelled => return Ok(()),
            SessionExit::Reconnect => {
                consecutive_reconnects = consecutive_reconnects.saturating_add(1);
                if reconnect_limit_exceeded(&config, consecutive_reconnects) {
                    return Err(PluginError::Failure(
                        "Feishu WebSocket reconnect limit exceeded".to_owned(),
                    ));
                }
                if sleep_or_cancel(config.reconnect_delay(), &cancel).await {
                    return Ok(());
                }
            }
        }
    }
}

async fn run_ws_session<H, Fut>(
    ws_stream: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    service_id: i32,
    config: &mut WsClientConfig,
    cancel: &AbortSignal,
    handler: &Arc<H>,
) -> SessionExit
where
    H: Fn(WsDataFrame) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = WsDataDispatchOutcome> + Send + 'static,
{
    let (mut ws_sink, mut ws_source) = ws_stream.split();
    let (out_tx, mut out_rx) = mpsc::channel::<WsMessage>(OUTBOUND_QUEUE_CAPACITY);
    let mut in_flight: JoinSet<()> = JoinSet::new();
    let handler_permits = Arc::new(Semaphore::new(MAX_IN_FLIGHT_HANDLERS));
    let mut fragments = FragmentAssembler::default();

    let mut ping_interval = config.ping_interval();
    let mut last_pong_at = Instant::now();
    let mut next_ping_at = last_pong_at + ping_interval;
    let mut stale_deadline = last_pong_at + ping_interval.saturating_mul(2);

    loop {
        let ping_sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(next_ping_at));
        let stale_sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(stale_deadline));

        tokio::select! {
            _ = cancel.wait() => {
                drop(out_tx);
                drain_and_close(&mut ws_sink, &mut out_rx, &mut in_flight).await;
                return SessionExit::Cancelled;
            }
            () = stale_sleep => {
                let _ = send_ws_message(&mut ws_sink, WsMessage::Close(None), WS_CLOSE_TIMEOUT).await;
                let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, ws_sink.flush()).await;
                return SessionExit::Reconnect;
            }
            () = ping_sleep => {
                let ping_frame = build_ping_frame(service_id);
                match send_ws_or_cancel(
                    &mut ws_sink,
                    WsMessage::Binary(ping_frame.encode().into()),
                    WS_SEND_TIMEOUT,
                    cancel,
                )
                .await
                {
                    SendOutcome::Sent => {}
                    SendOutcome::Failed => return SessionExit::Reconnect,
                    SendOutcome::Cancelled => {
                        drop(out_tx);
                        drain_and_close(&mut ws_sink, &mut out_rx, &mut in_flight).await;
                        return SessionExit::Cancelled;
                    }
                }
                next_ping_at = Instant::now() + ping_interval;
            }
            Some(outgoing) = out_rx.recv() => {
                match send_ws_or_cancel(&mut ws_sink, outgoing, WS_SEND_TIMEOUT, cancel).await {
                    SendOutcome::Sent => {}
                    SendOutcome::Failed => return SessionExit::Reconnect,
                    SendOutcome::Cancelled => {
                        drop(out_tx);
                        drain_and_close(&mut ws_sink, &mut out_rx, &mut in_flight).await;
                        return SessionExit::Cancelled;
                    }
                }
            }
            Some(_) = in_flight.join_next(), if !in_flight.is_empty() => {}
            incoming = ws_source.next() => {
                match incoming {
                    Some(Ok(WsMessage::Binary(bytes))) => {
                        let Ok(frame) = Pbbp2Frame::decode(&bytes) else {
                            continue;
                        };
                        match frame.method {
                            FRAME_METHOD_CONTROL => {
                                match frame.header(HEADER_TYPE) {
                                    Some(MESSAGE_TYPE_PONG) => {
                                        last_pong_at = Instant::now();
                                        if !frame.payload.is_empty()
                                            && let Ok(patch) = serde_json::from_slice::<WsClientConfigPatch>(&frame.payload)
                                        {
                                            config.apply_patch(&patch);
                                            ping_interval = config.ping_interval();
                                        }
                                        next_ping_at = last_pong_at + ping_interval;
                                        stale_deadline = last_pong_at + ping_interval.saturating_mul(2);
                                    }
                                    Some(MESSAGE_TYPE_PING) => {
                                        let mut pong = frame;
                                        pong.set_header(HEADER_TYPE, MESSAGE_TYPE_PONG);
                                        match send_ws_or_cancel(
                                            &mut ws_sink,
                                            WsMessage::Binary(pong.encode().into()),
                                            WS_SEND_TIMEOUT,
                                            cancel,
                                        )
                                        .await
                                        {
                                            SendOutcome::Sent => {}
                                            SendOutcome::Failed => return SessionExit::Reconnect,
                                            SendOutcome::Cancelled => {
                                                drop(out_tx);
                                                drain_and_close(&mut ws_sink, &mut out_rx, &mut in_flight).await;
                                                return SessionExit::Cancelled;
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            FRAME_METHOD_DATA => {
                                let frame_type = frame.header(HEADER_TYPE).unwrap_or_default().to_owned();
                                let message_id = frame.header(HEADER_MESSAGE_ID).map(str::to_owned);
                                let trace_id = frame.header(HEADER_TRACE_ID).map(str::to_owned);
                                let sum = frame.header_usize(HEADER_SUM).unwrap_or(1);
                                let seq = frame.header_usize(HEADER_SEQ).unwrap_or(0);

                                let assembled = fragments.push(
                                    message_id.as_deref().unwrap_or_default(),
                                    sum,
                                    seq,
                                    frame.payload,
                                    Instant::now(),
                                );
                                let Some(payload) = assembled else {
                                    continue;
                                };

                                let mut reply_template = Pbbp2Frame {
                                    seq_id: frame.seq_id,
                                    log_id: frame.log_id,
                                    service: frame.service,
                                    method: frame.method,
                                    headers: frame.headers,
                                    payload_encoding: frame.payload_encoding,
                                    payload_type: frame.payload_type,
                                    payload: Vec::new(),
                                    log_id_new: frame.log_id_new,
                                };
                                let Ok(permit) = Arc::clone(&handler_permits).try_acquire_owned() else {
                                    reply_template.set_header(HEADER_BIZ_RT, "0");
                                    reply_template.payload =
                                        encode_ack_payload(&WsDataDispatchOutcome::error(503));
                                    let _ = out_tx.try_send(WsMessage::Binary(
                                        reply_template.encode().into(),
                                    ));
                                    continue;
                                };
                                let tx = out_tx.clone();
                                let handler = Arc::clone(handler);
                                in_flight.spawn(async move {
                                    let _permit = permit;
                                    let started = Instant::now();
                                    let outcome = match frame_type.as_str() {
                                        MESSAGE_TYPE_EVENT | MESSAGE_TYPE_CARD => {
                                            handler(WsDataFrame {
                                                frame_type,
                                                message_id,
                                                trace_id,
                                                payload,
                                            })
                                            .await
                                        }
                                        _ => WsDataDispatchOutcome::ok(),
                                    };
                                    let biz_rt_ms = started.elapsed().as_millis().to_string();
                                    reply_template.set_header(HEADER_BIZ_RT, biz_rt_ms);
                                    reply_template.payload = encode_ack_payload(&outcome);
                                    let _ = tx
                                        .send(WsMessage::Binary(reply_template.encode().into()))
                                        .await;
                                });
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(WsMessage::Ping(data))) => {
                        match send_ws_or_cancel(
                            &mut ws_sink,
                            WsMessage::Pong(data),
                            WS_SEND_TIMEOUT,
                            cancel,
                        )
                        .await
                        {
                            SendOutcome::Sent => {}
                            SendOutcome::Failed => return SessionExit::Reconnect,
                            SendOutcome::Cancelled => {
                                drop(out_tx);
                                drain_and_close(&mut ws_sink, &mut out_rx, &mut in_flight).await;
                                return SessionExit::Cancelled;
                            }
                        }
                    }
                    Some(Ok(WsMessage::Pong(_) | WsMessage::Text(_) | WsMessage::Frame(_))) => {}
                    Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => {
                        let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, ws_sink.close()).await;
                        return SessionExit::Reconnect;
                    }
                }
            }
        }
    }
}

enum SendOutcome {
    Sent,
    Failed,
    Cancelled,
}

async fn send_ws_message<S>(ws_sink: &mut S, msg: WsMessage, timeout: Duration) -> bool
where
    S: futures::Sink<WsMessage> + Unpin,
{
    matches!(
        tokio::time::timeout(timeout, ws_sink.send(msg)).await,
        Ok(Ok(()))
    )
}

async fn send_ws_or_cancel<S>(
    ws_sink: &mut S,
    msg: WsMessage,
    timeout: Duration,
    cancel: &AbortSignal,
) -> SendOutcome
where
    S: futures::Sink<WsMessage> + Unpin,
{
    tokio::select! {
        _ = cancel.wait() => SendOutcome::Cancelled,
        sent = send_ws_message(ws_sink, msg, timeout) => {
            if sent {
                SendOutcome::Sent
            } else {
                SendOutcome::Failed
            }
        }
    }
}

async fn drain_and_close<S>(
    ws_sink: &mut S,
    out_rx: &mut mpsc::Receiver<WsMessage>,
    in_flight: &mut JoinSet<()>,
) where
    S: futures::Sink<WsMessage> + Unpin,
{
    let drain_deadline = tokio::time::Instant::now() + CANCEL_DRAIN_TIMEOUT;
    loop {
        let sleep = tokio::time::sleep_until(drain_deadline);
        tokio::select! {
            () = sleep => break,
            msg = out_rx.recv() => {
                match msg {
                    Some(message) => {
                        let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, ws_sink.send(message)).await;
                    }
                    None => break,
                }
            }
            Some(_) = in_flight.join_next(), if !in_flight.is_empty() => {}
        }
    }
    in_flight.abort_all();
    let _ = send_ws_message(ws_sink, WsMessage::Close(None), WS_CLOSE_TIMEOUT).await;
    let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, ws_sink.flush()).await;
}

async fn fetch_ws_endpoint(
    client: &FeishuAuthClient,
    cancel: &AbortSignal,
) -> Result<WsEndpoint, FeishuApiError> {
    let request = client
        .http()
        .post(client.api_url("/callback/ws/endpoint"))
        .header("locale", "zh")
        .json(&json!({
            "AppID": client.app_id(),
            "AppSecret": client.app_secret(),
        }));

    let response = tokio::select! {
        _ = cancel.wait() => return Err(FeishuApiError::Aborted),
        res = request.send() => res.map_err(|error| client.map_reqwest_error(error, None))?,
    };

    let status = response.status();
    let retry_after_ms = parse_retry_after_ms(response.headers());
    let bytes = tokio::select! {
        _ = cancel.wait() => return Err(FeishuApiError::Aborted),
        res = response.bytes() => res.map_err(|error| client.map_reqwest_error(error, None))?,
    };

    let payload = client.parse_feishu_json_response(status, retry_after_ms, &bytes, None)?;
    let data = payload.get("data").ok_or_else(|| {
        FeishuApiError::Decode("Feishu /callback/ws/endpoint response missing `data`".to_owned())
    })?;
    let url = data
        .get("URL")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            FeishuApiError::Decode(
                "Feishu /callback/ws/endpoint response missing non-empty `data.URL`".to_owned(),
            )
        })?
        .to_owned();

    let parsed_url = Url::parse(&url).map_err(|error| {
        FeishuApiError::Decode(format!(
            "Feishu /callback/ws/endpoint returned invalid URL: {error}"
        ))
    })?;
    if !matches!(parsed_url.scheme(), "ws" | "wss") {
        return Err(FeishuApiError::Decode(format!(
            "Feishu /callback/ws/endpoint returned unsupported scheme `{}`",
            parsed_url.scheme()
        )));
    }

    let service_id = parse_service_id(&parsed_url);
    let client_config = data
        .get("ClientConfig")
        .filter(|value| !value.is_null())
        .map(|value| serde_json::from_value::<WsClientConfigPatch>(value.clone()))
        .transpose()
        .map_err(|error| {
            FeishuApiError::Decode(format!(
                "Feishu /callback/ws/endpoint invalid ClientConfig: {error}"
            ))
        })?;

    Ok(WsEndpoint {
        url,
        service_id,
        client_config,
    })
}

fn parse_service_id(url: &Url) -> i32 {
    url.query_pairs()
        .find(|(key, _)| key == "service_id")
        .and_then(|(_, value)| value.parse::<i32>().ok())
        .unwrap_or(0)
}

fn build_ping_frame(service_id: i32) -> Pbbp2Frame {
    Pbbp2Frame {
        seq_id: 0,
        log_id: 0,
        service: service_id,
        method: FRAME_METHOD_CONTROL,
        headers: vec![Pbbp2Header {
            key: HEADER_TYPE.to_owned(),
            value: MESSAGE_TYPE_PING.to_owned(),
        }],
        payload_encoding: String::new(),
        payload_type: String::new(),
        payload: Vec::new(),
        log_id_new: String::new(),
    }
}

fn encode_ack_payload(outcome: &WsDataDispatchOutcome) -> Vec<u8> {
    let body = if let Some(ref data) = outcome.data_json {
        let encoded_bytes = serde_json::to_vec(data).unwrap_or_default();
        let encoded_b64 = base64::engine::general_purpose::STANDARD.encode(encoded_bytes);
        json!({
            "code": outcome.code,
            "data": encoded_b64,
        })
    } else {
        json!({
            "code": outcome.code,
        })
    };
    serde_json::to_vec(&body).unwrap_or_else(|_| br#"{"code":200}"#.to_vec())
}

fn reconnect_limit_exceeded(config: &WsClientConfig, attempts: u32) -> bool {
    config.reconnect_count >= 0 && attempts > config.reconnect_count as u32
}

async fn sleep_or_cancel(delay: Duration, cancel: &AbortSignal) -> bool {
    if delay.is_zero() {
        return cancel.is_aborted();
    }
    tokio::select! {
        _ = cancel.wait() => true,
        () = tokio::time::sleep(delay) => false,
    }
}

fn jitter_duration(max_nonce: Duration) -> Duration {
    let max_ms = u64::try_from(max_nonce.as_millis()).unwrap_or(u64::MAX);
    if max_ms == 0 {
        return Duration::ZERO;
    }
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(max_ms);
    let sample = hasher.finish();
    Duration::from_millis(sample % max_ms.saturating_add(1))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
    use axum::extract::{Query, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use pi_plugin::AbortHandle;
    use serde::Deserialize;
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio::sync::{Mutex, Notify};

    use super::*;
    use crate::FeishuOptions;
    use crate::ws_proto::{
        FRAME_METHOD_CONTROL, FRAME_METHOD_DATA, HEADER_BIZ_RT, HEADER_MESSAGE_ID, HEADER_SEQ,
        HEADER_SUM, HEADER_TYPE, MESSAGE_TYPE_CARD, MESSAGE_TYPE_EVENT, MESSAGE_TYPE_PING,
        MESSAGE_TYPE_PONG, Pbbp2Frame, Pbbp2Header,
    };

    const WS_APP_ID: &str = "cli_ws_test_001";
    const WS_APP_SECRET: &str = "sec_ws_test_secret_001";

    #[derive(Clone)]
    struct MockWsServerState {
        ws_base_url: String,
        endpoint_hits: Arc<AtomicUsize>,
        conn2_ready: Arc<Notify>,
        conn2_saw_drain_ack: Arc<AtomicBool>,
        conn2_saw_close: Arc<AtomicBool>,
        conn2_closed_notify: Arc<Notify>,
        conn1_done_ack: Arc<Mutex<Option<String>>>,
    }

    #[derive(Deserialize)]
    struct WsQuery {
        service_id: i32,
        conn: usize,
    }

    async fn handle_mock_ws(mut socket: WebSocket, query: WsQuery, state: MockWsServerState) {
        assert_eq!(query.service_id, 42);
        if query.conn == 1 {
            // 1. Wait for client's first pbbp2 ping and reply with pong containing updated ClientConfig.
            let ping_frame = loop {
                let Some(Ok(msg)) = socket.recv().await else {
                    panic!("conn 1 closed before receiving ping");
                };
                if let AxumWsMessage::Binary(bytes) = msg {
                    let frame = Pbbp2Frame::decode(&bytes).expect("decode ping frame");
                    if frame.method == FRAME_METHOD_CONTROL
                        && frame.header(HEADER_TYPE) == Some(MESSAGE_TYPE_PING)
                    {
                        break frame;
                    }
                }
            };
            assert_eq!(ping_frame.service, 42);

            let pong_payload = serde_json::to_vec(&json!({
                "ReconnectCount": -1,
                "ReconnectInterval": 0,
                "ReconnectNonce": 0,
                "PingInterval": 0.2
            }))
            .unwrap();
            let pong = Pbbp2Frame {
                seq_id: ping_frame.seq_id,
                log_id: ping_frame.log_id,
                service: 42,
                method: FRAME_METHOD_CONTROL,
                headers: vec![Pbbp2Header {
                    key: HEADER_TYPE.to_owned(),
                    value: MESSAGE_TYPE_PONG.to_owned(),
                }],
                payload: pong_payload,
                ..Pbbp2Frame::default()
            };
            socket
                .send(AxumWsMessage::Binary(pong.encode().into()))
                .await
                .expect("send pong");

            // 2. Push a 2-fragment method=1 "event" frame out-of-order (seq=1 then seq=0).
            let event_json = br#"{"schema":"2.0","header":{"event_type":"im.message.receive_v1"},"event":{"text":"hello"}}"#;
            let split_at = event_json.len() / 2;
            let frag1 = Pbbp2Frame {
                seq_id: 101,
                log_id: 201,
                service: 42,
                method: FRAME_METHOD_DATA,
                headers: vec![
                    Pbbp2Header {
                        key: HEADER_TYPE.to_owned(),
                        value: MESSAGE_TYPE_EVENT.to_owned(),
                    },
                    Pbbp2Header {
                        key: HEADER_MESSAGE_ID.to_owned(),
                        value: "msg-frag-1".to_owned(),
                    },
                    Pbbp2Header {
                        key: HEADER_SUM.to_owned(),
                        value: "2".to_owned(),
                    },
                    Pbbp2Header {
                        key: HEADER_SEQ.to_owned(),
                        value: "1".to_owned(),
                    },
                ],
                payload: event_json[split_at..].to_vec(),
                ..Pbbp2Frame::default()
            };
            let frag0 = Pbbp2Frame {
                seq_id: 102,
                log_id: 202,
                service: 42,
                method: FRAME_METHOD_DATA,
                headers: vec![
                    Pbbp2Header {
                        key: HEADER_TYPE.to_owned(),
                        value: MESSAGE_TYPE_EVENT.to_owned(),
                    },
                    Pbbp2Header {
                        key: HEADER_MESSAGE_ID.to_owned(),
                        value: "msg-frag-1".to_owned(),
                    },
                    Pbbp2Header {
                        key: HEADER_SUM.to_owned(),
                        value: "2".to_owned(),
                    },
                    Pbbp2Header {
                        key: HEADER_SEQ.to_owned(),
                        value: "0".to_owned(),
                    },
                ],
                payload: event_json[..split_at].to_vec(),
                ..Pbbp2Frame::default()
            };
            let event_sent_at = Instant::now();
            socket
                .send(AxumWsMessage::Binary(frag1.encode().into()))
                .await
                .expect("send event fragment 1");
            socket
                .send(AxumWsMessage::Binary(frag0.encode().into()))
                .await
                .expect("send event fragment 0");

            // Receive event ACK (< 3s) with biz_rt header and {"code": 200}.
            let event_ack = loop {
                let msg = tokio::time::timeout(Duration::from_secs(3), socket.recv())
                    .await
                    .expect("event ACK timeout")
                    .expect("ws open")
                    .expect("ws frame");
                if let AxumWsMessage::Binary(bytes) = msg {
                    let frame = Pbbp2Frame::decode(&bytes).expect("decode event ack");
                    if frame.method == FRAME_METHOD_DATA {
                        break frame;
                    }
                }
            };
            assert!(event_sent_at.elapsed() < Duration::from_secs(3));
            assert_eq!(event_ack.seq_id, 102);
            assert!(event_ack.header(HEADER_BIZ_RT).is_some());
            let ack_json: Value = serde_json::from_slice(&event_ack.payload).expect("ack json");
            assert_eq!(ack_json["code"], 200);

            // 3. Push a method=1 "card" frame and assert <3s ACK carries biz_rt + base64 data.
            let card_frame = Pbbp2Frame {
                seq_id: 103,
                log_id: 203,
                service: 42,
                method: FRAME_METHOD_DATA,
                headers: vec![
                    Pbbp2Header {
                        key: HEADER_TYPE.to_owned(),
                        value: MESSAGE_TYPE_CARD.to_owned(),
                    },
                    Pbbp2Header {
                        key: HEADER_MESSAGE_ID.to_owned(),
                        value: "msg-card-1".to_owned(),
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
                payload: br#"{"action":{"value":{"kind":"approval"}}}"#.to_vec(),
                ..Pbbp2Frame::default()
            };
            let card_sent_at = Instant::now();
            socket
                .send(AxumWsMessage::Binary(card_frame.encode().into()))
                .await
                .expect("send card frame");

            let card_ack = loop {
                let msg = tokio::time::timeout(Duration::from_secs(3), socket.recv())
                    .await
                    .expect("card ACK timeout")
                    .expect("ws open")
                    .expect("ws frame");
                if let AxumWsMessage::Binary(bytes) = msg {
                    let frame = Pbbp2Frame::decode(&bytes).expect("decode card ack");
                    if frame.method == FRAME_METHOD_DATA {
                        break frame;
                    }
                }
            };
            assert!(card_sent_at.elapsed() < Duration::from_secs(3));
            assert_eq!(card_ack.seq_id, 103);
            assert!(card_ack.header(HEADER_BIZ_RT).is_some());
            let card_ack_json: Value =
                serde_json::from_slice(&card_ack.payload).expect("card ack json");
            assert_eq!(card_ack_json["code"], 200);
            let encoded_data = card_ack_json["data"]
                .as_str()
                .expect("card ack must include base64 data");
            let decoded_data_bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded_data)
                .expect("valid base64 card data");
            let decoded_data: Value =
                serde_json::from_slice(&decoded_data_bytes).expect("valid card data json");
            assert_eq!(decoded_data["toast"]["type"], "success");
            *state.conn1_done_ack.lock().await = Some("ok".to_owned());

            // 4. Stop answering pongs -> client must detect 2 * PingInterval staleness and disconnect.
            while let Some(Ok(msg)) = socket.recv().await {
                if matches!(msg, AxumWsMessage::Close(_)) {
                    break;
                }
            }
        } else {
            // Reconnected session: wait for client's ping to confirm run_ws_session is active,
            // push one in-flight event frame, and verify cancel drains its ACK before WS Close.
            loop {
                let Some(Ok(msg)) = socket.recv().await else {
                    return;
                };
                if let AxumWsMessage::Binary(bytes) = msg
                    && let Ok(frame) = Pbbp2Frame::decode(&bytes)
                    && frame.method == FRAME_METHOD_CONTROL
                    && frame.header(HEADER_TYPE) == Some(MESSAGE_TYPE_PING)
                {
                    break;
                }
            }

            let drain_frame = Pbbp2Frame {
                seq_id: 201,
                log_id: 301,
                service: 42,
                method: FRAME_METHOD_DATA,
                headers: vec![
                    Pbbp2Header {
                        key: HEADER_TYPE.to_owned(),
                        value: MESSAGE_TYPE_EVENT.to_owned(),
                    },
                    Pbbp2Header {
                        key: HEADER_MESSAGE_ID.to_owned(),
                        value: "msg-drain-1".to_owned(),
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
                payload: br#"{"event":{"text":"drain-me"}}"#.to_vec(),
                ..Pbbp2Frame::default()
            };
            socket
                .send(AxumWsMessage::Binary(drain_frame.encode().into()))
                .await
                .expect("send drain event frame");

            while let Some(Ok(msg)) = socket.recv().await {
                match msg {
                    AxumWsMessage::Binary(bytes) => {
                        if let Ok(frame) = Pbbp2Frame::decode(&bytes)
                            && frame.method == FRAME_METHOD_DATA
                            && frame.seq_id == 201
                        {
                            state.conn2_saw_drain_ack.store(true, Ordering::SeqCst);
                        }
                    }
                    AxumWsMessage::Close(_) => {
                        state.conn2_saw_close.store(true, Ordering::SeqCst);
                        state.conn2_closed_notify.notify_one();
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn client_config_parses_feishu_integer_seconds_and_service_id() {
        let patch: WsClientConfigPatch = serde_json::from_value(json!({
            "ReconnectCount": -1,
            "ReconnectInterval": 120,
            "ReconnectNonce": 30,
            "PingInterval": 120
        }))
        .expect("parse real Feishu ClientConfig");
        let mut cfg = WsClientConfig::default();
        cfg.apply_patch(&patch);
        assert_eq!(cfg.reconnect_count, -1);
        assert_eq!(cfg.ping_interval(), Duration::from_secs(120));

        let url =
            Url::parse("wss://msg-frontier.feishu.cn/ws/v2?fpid=1&service_id=33554678&device_id=9")
                .unwrap();
        assert_eq!(parse_service_id(&url), 33_554_678);
    }

    #[tokio::test]
    async fn ws_client_handshakes_pings_dispatches_event_and_card_frames_reconnects_on_stale_pong_and_drains_on_cancel()
     {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock WS server");
        let addr = listener.local_addr().expect("mock WS addr");
        let base_url = format!("http://{addr}");
        let state = MockWsServerState {
            ws_base_url: format!("ws://{addr}"),
            endpoint_hits: Arc::new(AtomicUsize::new(0)),
            conn2_ready: Arc::new(Notify::new()),
            conn2_saw_drain_ack: Arc::new(AtomicBool::new(false)),
            conn2_saw_close: Arc::new(AtomicBool::new(false)),
            conn2_closed_notify: Arc::new(Notify::new()),
            conn1_done_ack: Arc::new(Mutex::new(None)),
        };

        let app = Router::new()
            .route(
                "/callback/ws/endpoint",
                post(
                    |State(state): State<MockWsServerState>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        assert_eq!(
                            headers.get("locale").and_then(|v| v.to_str().ok()),
                            Some("zh")
                        );
                        assert_eq!(body["AppID"], WS_APP_ID);
                        assert_eq!(body["AppSecret"], WS_APP_SECRET);
                        let hit = state.endpoint_hits.fetch_add(1, Ordering::SeqCst) + 1;
                        (
                            StatusCode::OK,
                            Json(json!({
                                "code": 0,
                                "msg": "ok",
                                "data": {
                                    "URL": format!("{}/ws?service_id=42&conn={hit}", state.ws_base_url),
                                    "ClientConfig": {
                                        "ReconnectCount": -1,
                                        "ReconnectInterval": 0,
                                        "ReconnectNonce": 0,
                                        "PingInterval": 0.25
                                    }
                                }
                            })),
                        )
                    },
                ),
            )
            .route(
                "/ws",
                get(
                    |ws: WebSocketUpgrade,
                     Query(query): Query<WsQuery>,
                     State(state): State<MockWsServerState>| async move {
                        ws.on_upgrade(move |socket| handle_mock_ws(socket, query, state))
                            .into_response()
                    },
                ),
            )
            .with_state(state.clone());

        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let options = FeishuOptions {
            domain: base_url,
            app_id: WS_APP_ID.to_owned(),
            app_secret: Some(WS_APP_SECRET.to_owned()),
            ..FeishuOptions::default()
        };
        let auth = FeishuAuthClient::from_options(&options).expect("build auth client");
        let (abort_handle, cancel) = AbortHandle::new();

        let dispatched = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
        let dispatched_clone = Arc::clone(&dispatched);
        let drain_started = Arc::clone(&state.conn2_ready);

        let loop_task = tokio::spawn(async move {
            run_feishu_ws_loop(auth, cancel, move |frame| {
                let dispatched = Arc::clone(&dispatched_clone);
                let drain_started = Arc::clone(&drain_started);
                async move {
                    if frame.message_id.as_deref() == Some("msg-drain-1") {
                        drain_started.notify_one();
                        tokio::time::sleep(Duration::from_millis(60)).await;
                    }
                    dispatched
                        .lock()
                        .await
                        .push((frame.frame_type.clone(), frame.payload.clone()));
                    if frame.frame_type == MESSAGE_TYPE_CARD {
                        WsDataDispatchOutcome::ok_with_data(json!({
                            "toast": { "type": "success", "content": "approved" }
                        }))
                    } else {
                        WsDataDispatchOutcome::ok()
                    }
                }
            })
            .await
        });

        // Wait until stale pong detection triggers a fresh /callback/ws/endpoint reconnect
        // and the in-flight handler on connection #2 has started.
        tokio::time::timeout(Duration::from_secs(5), state.conn2_ready.notified())
            .await
            .expect("client must detect stale pong and reconnect with fresh endpoint");

        assert_eq!(state.endpoint_hits.load(Ordering::SeqCst), 2);
        assert_eq!(state.conn1_done_ack.lock().await.as_deref(), Some("ok"));

        // Trigger graceful cancel drain while msg-drain-1 handler is still in flight.
        abort_handle.abort();
        let exit = tokio::time::timeout(Duration::from_secs(3), loop_task)
            .await
            .expect("ws loop must exit promptly on cancel")
            .expect("ws loop task join");
        assert!(
            exit.is_ok(),
            "ws loop must exit cleanly on cancel: {exit:?}"
        );

        tokio::time::timeout(Duration::from_secs(2), state.conn2_closed_notify.notified())
            .await
            .expect("server must receive WebSocket Close frame on cancel");
        assert!(
            state.conn2_saw_drain_ack.load(Ordering::SeqCst),
            "cancel drain must flush in-flight ACK before closing WebSocket"
        );
        assert!(
            state.conn2_saw_close.load(Ordering::SeqCst),
            "cancel drain must send a WebSocket Close frame"
        );

        let seen = dispatched.lock().await;
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0].0, MESSAGE_TYPE_EVENT);
        let parsed_event: Value = serde_json::from_slice(&seen[0].1).unwrap();
        assert_eq!(parsed_event["event"]["text"], "hello");
        assert_eq!(seen[1].0, MESSAGE_TYPE_CARD);
        assert_eq!(seen[2].0, MESSAGE_TYPE_EVENT);
    }
}
