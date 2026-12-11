use std::fmt;
use std::future::Future;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pi_plugin::AbortSignal;
use pi_plugin::channel::ChannelDeliveryError;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock};
use url::Url;

use crate::FeishuOptions;

/// Proactive refresh lead window before token expiry (5 minutes).
pub(crate) const TOKEN_REFRESH_LEAD_TIME: Duration = Duration::from_secs(5 * 60);
const DEFAULT_TOKEN_EXPIRE_SECS: u64 = 7_200;
const MAX_TOKEN_EXPIRE_SECS: u64 = 30 * 24 * 3_600;
const MAX_ERROR_BODY_SCAN_BYTES: usize = 8 * 1024;
const MAX_ERROR_PREVIEW_CHARS: usize = 256;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Feishu Open Platform invalid/expired tenant_access_token codes.
pub(crate) const FEISHU_CODE_TOKEN_INVALID_1: i64 = 99_991_663;
pub(crate) const FEISHU_CODE_TOKEN_INVALID_2: i64 = 99_991_668;
/// Feishu Open Platform rate-limit codes.
pub(crate) const FEISHU_CODE_RATE_LIMITED_1: i64 = 99_991_400;
pub(crate) const FEISHU_CODE_RATE_LIMITED_2: i64 = 230_020;

#[derive(Debug, thiserror::Error)]
pub(crate) enum FeishuApiError {
    #[error("feishu configuration error: {0}")]
    Config(String),
    #[error("feishu HTTP transport error (status {status:?}): {message}")]
    Http {
        status: Option<u16>,
        message: String,
        retry_after_ms: Option<u64>,
    },
    #[error("feishu API error (code {code}, status {http_status}): {msg}")]
    Api {
        code: i64,
        msg: String,
        http_status: u16,
        retry_after_ms: Option<u64>,
    },
    #[error("feishu response decode error: {0}")]
    Decode(String),
    #[error("feishu operation aborted")]
    Aborted,
}

impl FeishuApiError {
    pub(crate) fn is_token_invalid(&self) -> bool {
        match self {
            Self::Api {
                code, http_status, ..
            } => {
                *http_status == 401
                    || *code == FEISHU_CODE_TOKEN_INVALID_1
                    || *code == FEISHU_CODE_TOKEN_INVALID_2
            }
            Self::Http {
                status: Some(401), ..
            } => true,
            _ => false,
        }
    }

    pub(crate) fn is_rate_limited(&self) -> bool {
        match self {
            Self::Api {
                code, http_status, ..
            } => {
                *http_status == 429
                    || *code == FEISHU_CODE_RATE_LIMITED_1
                    || *code == FEISHU_CODE_RATE_LIMITED_2
            }
            Self::Http {
                status: Some(429), ..
            } => true,
            _ => false,
        }
    }

    pub(crate) fn retry_after_ms(&self) -> Option<u64> {
        match self {
            Self::Api { retry_after_ms, .. } | Self::Http { retry_after_ms, .. } => *retry_after_ms,
            _ => None,
        }
    }

    pub(crate) fn to_delivery_error(&self) -> ChannelDeliveryError {
        match self {
            Self::Aborted => ChannelDeliveryError::Aborted,
            err if err.is_rate_limited() => {
                ChannelDeliveryError::retryable(err.to_string(), err.retry_after_ms())
            }
            Self::Http {
                status: None | Some(408) | Some(500..=599),
                retry_after_ms,
                ..
            } => ChannelDeliveryError::retryable(self.to_string(), *retry_after_ms),
            Self::Api {
                http_status: 408 | 500..=599,
                retry_after_ms,
                ..
            } => ChannelDeliveryError::retryable(self.to_string(), *retry_after_ms),
            _ => ChannelDeliveryError::permanent(self.to_string()),
        }
    }

    pub(crate) fn api_code(&self) -> Option<i64> {
        match self {
            Self::Api { code, .. } => Some(*code),
            _ => None,
        }
    }

    pub(crate) fn http_status(&self) -> Option<u16> {
        match self {
            Self::Api { http_status, .. } => Some(*http_status),
            Self::Http { status, .. } => *status,
            _ => None,
        }
    }
}

struct CachedToken {
    token: String,
    refresh_at: Instant,
}

impl fmt::Debug for CachedToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CachedToken")
            .field("token", &"<redacted>")
            .field("refresh_at", &self.refresh_at)
            .finish()
    }
}

struct AuthClientInner {
    http: reqwest::Client,
    base_url: String,
    app_id: String,
    app_secret: String,
    refresh_lead_time: Duration,
    token_cache: RwLock<Option<CachedToken>>,
    refresh_lock: Mutex<()>,
    bot_open_id_cache: RwLock<Option<String>>,
    bot_info_lock: Mutex<()>,
}

/// Shared Feishu Open Platform auth client, single-flight token cache, and bot identity cache.
#[derive(Clone)]
pub(crate) struct FeishuAuthClient {
    inner: Arc<AuthClientInner>,
}

impl fmt::Debug for FeishuAuthClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FeishuAuthClient")
            .field("base_url", &self.inner.base_url)
            .field("app_id", &self.inner.app_id)
            .field("app_secret", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl FeishuAuthClient {
    pub(crate) fn from_options(options: &FeishuOptions) -> Result<Self, FeishuApiError> {
        let app_id = options.app_id.trim();
        if app_id.is_empty() {
            return Err(FeishuApiError::Config(
                "Feishu appId must not be empty".to_owned(),
            ));
        }
        let base_url = options
            .resolve_base_url()
            .map_err(|error| FeishuApiError::Config(error.to_string()))?;
        let app_secret = options
            .resolve_app_secret()
            .map_err(|error| FeishuApiError::Config(error.to_string()))?;

        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut builder = reqwest::Client::builder()
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .timeout(HTTP_REQUEST_TIMEOUT)
            .pool_idle_timeout(Duration::from_secs(60));
        if is_loopback_base_url(&base_url) {
            builder = builder.no_proxy();
        }
        let http = builder.build().map_err(|error| FeishuApiError::Http {
            status: None,
            message: format!("failed to build Feishu HTTP client: {error}"),
            retry_after_ms: None,
        })?;

        Ok(Self {
            inner: Arc::new(AuthClientInner {
                http,
                base_url,
                app_id: app_id.to_owned(),
                app_secret,
                refresh_lead_time: TOKEN_REFRESH_LEAD_TIME,
                token_cache: RwLock::new(None),
                refresh_lock: Mutex::new(()),
                bot_open_id_cache: RwLock::new(None),
                bot_info_lock: Mutex::new(()),
            }),
        })
    }

    pub(crate) fn http(&self) -> &reqwest::Client {
        &self.inner.http
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.inner.base_url
    }

    pub(crate) fn app_id(&self) -> &str {
        &self.inner.app_id
    }

    pub(crate) fn app_secret(&self) -> &str {
        &self.inner.app_secret
    }

    pub(crate) fn api_url(&self, path: &str) -> String {
        if path.starts_with('/') {
            format!("{}{path}", self.inner.base_url)
        } else {
            format!("{}/{path}", self.inner.base_url)
        }
    }

    /// Redacts `app_secret`, any explicit bearer token, and any cached token from diagnostic text.
    pub(crate) fn redact_text(&self, raw: &str, token: Option<&str>) -> String {
        let mut sanitized = raw.to_owned();
        if !self.inner.app_secret.is_empty() {
            sanitized = sanitized.replace(&self.inner.app_secret, "<redacted>");
        }
        if let Some(token) = token.filter(|t| !t.is_empty()) {
            sanitized = sanitized.replace(token, "<redacted>");
        }
        if let Ok(guard) = self.inner.token_cache.try_read()
            && let Some(cached) = guard.as_ref()
            && !cached.token.is_empty()
        {
            sanitized = sanitized.replace(&cached.token, "<redacted>");
        }
        sanitized
    }

    pub(crate) fn map_reqwest_error(
        &self,
        error: reqwest::Error,
        token: Option<&str>,
    ) -> FeishuApiError {
        FeishuApiError::Http {
            status: error.status().map(|s| s.as_u16()),
            message: self.redact_text(&error.to_string(), token),
            retry_after_ms: None,
        }
    }

    pub(crate) fn parse_feishu_json_response(
        &self,
        status: StatusCode,
        retry_after_ms: Option<u64>,
        body: &[u8],
        token: Option<&str>,
    ) -> Result<Value, FeishuApiError> {
        let parsed: Value = match serde_json::from_slice(body) {
            Ok(value) => value,
            Err(error) => {
                if !status.is_success() {
                    let scan = &body[..body.len().min(MAX_ERROR_BODY_SCAN_BYTES)];
                    let redacted = self.redact_text(&String::from_utf8_lossy(scan), token);
                    let preview: String = redacted.chars().take(MAX_ERROR_PREVIEW_CHARS).collect();
                    return Err(FeishuApiError::Http {
                        status: Some(status.as_u16()),
                        message: preview,
                        retry_after_ms,
                    });
                }
                return Err(FeishuApiError::Decode(self.redact_text(
                    &format!("invalid Feishu JSON response: {error}"),
                    token,
                )));
            }
        };

        let code = parsed.get("code").and_then(Value::as_i64);
        let msg = parsed
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or_default();

        if !status.is_success() {
            let api_code = code.unwrap_or(i64::from(status.as_u16()));
            let message = if msg.is_empty() {
                status.canonical_reason().unwrap_or("HTTP error")
            } else {
                msg
            };
            return Err(FeishuApiError::Api {
                code: api_code,
                msg: self.redact_text(message, token),
                http_status: status.as_u16(),
                retry_after_ms,
            });
        }

        if let Some(code) = code
            && code != 0
        {
            return Err(FeishuApiError::Api {
                code,
                msg: self.redact_text(msg, token),
                http_status: status.as_u16(),
                retry_after_ms,
            });
        }

        Ok(parsed)
    }

    /// Returns a cached `tenant_access_token`, single-flight refreshing 5 minutes before expiry.
    pub(crate) async fn tenant_access_token(&self) -> Result<String, FeishuApiError> {
        {
            let guard = self.inner.token_cache.read().await;
            if let Some(cached) = guard.as_ref()
                && Instant::now() < cached.refresh_at
            {
                return Ok(cached.token.clone());
            }
        }

        let _refresh_guard = self.inner.refresh_lock.lock().await;
        {
            let guard = self.inner.token_cache.read().await;
            if let Some(cached) = guard.as_ref()
                && Instant::now() < cached.refresh_at
            {
                return Ok(cached.token.clone());
            }
        }

        let fresh = self.fetch_tenant_access_token().await?;
        let token = fresh.token.clone();
        *self.inner.token_cache.write().await = Some(fresh);
        Ok(token)
    }

    /// Invalidates the cached token only if it still matches `stale` (compare-and-clear).
    pub(crate) async fn invalidate_token(&self, stale: &str) {
        let mut guard = self.inner.token_cache.write().await;
        if guard.as_ref().is_some_and(|cached| cached.token == stale) {
            *guard = None;
        }
    }

    /// Executes an authenticated operation with single-shot invalidation & refresh on 401 / `99991663` / `99991668`.
    pub(crate) async fn with_bearer_retry<T, F, Fut>(&self, mut op: F) -> Result<T, FeishuApiError>
    where
        F: FnMut(String) -> Fut,
        Fut: Future<Output = Result<T, FeishuApiError>>,
    {
        let token = self.tenant_access_token().await?;
        match op(token.clone()).await {
            Ok(value) => Ok(value),
            Err(error) if error.is_token_invalid() => {
                self.invalidate_token(&token).await;
                let refreshed = self.tenant_access_token().await?;
                op(refreshed).await
            }
            Err(error) => Err(error),
        }
    }

    /// Executes an authenticated JSON REST call with single-shot token refresh retry and optional cancellation.
    pub(crate) async fn request_json(
        &self,
        method: Method,
        url: Url,
        body: Option<&Value>,
        cancel: Option<&AbortSignal>,
    ) -> Result<Value, FeishuApiError> {
        if cancel.is_some_and(AbortSignal::is_aborted) {
            return Err(FeishuApiError::Aborted);
        }
        let body_bytes = match body {
            Some(value) => Some(Arc::new(serde_json::to_vec(value).map_err(|err| {
                FeishuApiError::Decode(format!("failed to serialize Feishu request JSON: {err}"))
            })?)),
            None => None,
        };
        let fut = self.with_bearer_retry(|token| {
            let client = self.clone();
            let method = method.clone();
            let url = url.clone();
            let body_bytes = body_bytes.clone();
            async move {
                let mut req = client.http().request(method, url).bearer_auth(&token);
                if let Some(bytes) = body_bytes {
                    req = req
                        .header(
                            reqwest::header::CONTENT_TYPE,
                            "application/json; charset=utf-8",
                        )
                        .body((*bytes).clone());
                }

                let response = req
                    .send()
                    .await
                    .map_err(|err| client.map_reqwest_error(err, Some(&token)))?;

                let status = response.status();
                let retry_after_ms = parse_retry_after_ms(response.headers());
                let bytes = response
                    .bytes()
                    .await
                    .map_err(|err| client.map_reqwest_error(err, Some(&token)))?;
                client.parse_feishu_json_response(status, retry_after_ms, &bytes, Some(&token))
            }
        });

        match cancel {
            Some(sig) => tokio::select! {
                _ = sig.wait() => Err(FeishuApiError::Aborted),
                res = fut => res,
            },
            None => fut.await,
        }
    }

    /// Probes and caches the bot's own `open_id` via `GET /open-apis/bot/v3/info`.
    pub(crate) async fn bot_open_id(&self) -> Result<Option<String>, FeishuApiError> {
        {
            let guard = self.inner.bot_open_id_cache.read().await;
            if let Some(open_id) = guard.as_ref() {
                return Ok(Some(open_id.clone()));
            }
        }

        let _probe_guard = self.inner.bot_info_lock.lock().await;
        {
            let guard = self.inner.bot_open_id_cache.read().await;
            if let Some(open_id) = guard.as_ref() {
                return Ok(Some(open_id.clone()));
            }
        }

        let payload = self
            .with_bearer_retry(|token| {
                let client = self.clone();
                async move {
                    let response = client
                        .http()
                        .get(client.api_url("/open-apis/bot/v3/info"))
                        .bearer_auth(&token)
                        .send()
                        .await
                        .map_err(|error| client.map_reqwest_error(error, Some(&token)))?;
                    let status = response.status();
                    let retry_after_ms = parse_retry_after_ms(response.headers());
                    let bytes = response
                        .bytes()
                        .await
                        .map_err(|error| client.map_reqwest_error(error, Some(&token)))?;
                    client.parse_feishu_json_response(status, retry_after_ms, &bytes, Some(&token))
                }
            })
            .await?;

        let open_id = extract_bot_open_id(&payload);
        if let Some(ref open_id) = open_id {
            *self.inner.bot_open_id_cache.write().await = Some(open_id.clone());
        }
        Ok(open_id)
    }

    /// Returns the currently cached `bot_open_id` without issuing network I/O.
    pub(crate) async fn cached_bot_open_id(&self) -> Option<String> {
        self.inner.bot_open_id_cache.read().await.clone()
    }

    async fn fetch_tenant_access_token(&self) -> Result<CachedToken, FeishuApiError> {
        let response = self
            .inner
            .http
            .post(self.api_url("/open-apis/auth/v3/tenant_access_token/internal"))
            .json(&json!({
                "app_id": self.inner.app_id,
                "app_secret": self.inner.app_secret,
            }))
            .send()
            .await
            .map_err(|error| self.map_reqwest_error(error, None))?;

        let status = response.status();
        let retry_after_ms = parse_retry_after_ms(response.headers());
        let bytes = response
            .bytes()
            .await
            .map_err(|error| self.map_reqwest_error(error, None))?;
        let payload = self.parse_feishu_json_response(status, retry_after_ms, &bytes, None)?;

        let token = payload
            .get("tenant_access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                FeishuApiError::Decode(
                    "Feishu tenant_access_token response missing non-empty tenant_access_token"
                        .to_owned(),
                )
            })?
            .to_owned();

        let expire_secs = payload
            .get("expire")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TOKEN_EXPIRE_SECS)
            .min(MAX_TOKEN_EXPIRE_SECS);
        let refresh_after =
            Duration::from_secs(expire_secs).saturating_sub(self.inner.refresh_lead_time);
        let refresh_at = Instant::now() + refresh_after;

        Ok(CachedToken { token, refresh_at })
    }
}

pub(crate) fn parse_retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    raw.parse::<u64>()
        .ok()
        .map(|secs| secs.saturating_mul(1_000))
}

fn extract_bot_open_id(payload: &Value) -> Option<String> {
    payload
        .get("bot")
        .and_then(|bot| bot.get("open_id"))
        .or_else(|| {
            payload
                .get("data")
                .and_then(|data| data.get("bot"))
                .and_then(|bot| bot.get("open_id"))
        })
        .or_else(|| payload.get("data").and_then(|data| data.get("open_id")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn is_loopback_base_url(base_url: &str) -> bool {
    let Ok(parsed) = Url::parse(base_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{FEISHU_OPEN_BASE_URL, FeishuCardMode, LARK_OPEN_BASE_URL};

    const TEST_APP_ID: &str = "cli_test_app_001";
    const TEST_APP_SECRET: &str = "sec_super_sensitive_do_not_leak_987654";

    #[derive(Clone, Default)]
    struct MockAuthState {
        token_hits: Arc<AtomicUsize>,
        bot_info_hits: Arc<AtomicUsize>,
        api_hits: Arc<AtomicUsize>,
        permanent_fail_hits: Arc<AtomicUsize>,
    }

    async fn spawn_mock_server(state: MockAuthState) -> String {
        let app = Router::new()
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(
                    |State(state): State<MockAuthState>, Json(body): Json<Value>| async move {
                        assert_eq!(body["app_id"], TEST_APP_ID);
                        assert_eq!(body["app_secret"], TEST_APP_SECRET);
                        let hit = state.token_hits.fetch_add(1, Ordering::SeqCst) + 1;
                        let (token, expire) = match hit {
                            // Inside the 5-minute refresh lead window (240s <= 300s) -> must refresh on next call.
                            1 => ("t-tok-expiring-soon", 240_u64),
                            // Full 2h lifetime -> must be served from cache until invalidated.
                            2 => ("t-tok-v1", 7200_u64),
                            // Refreshed after 99991663 invalidation.
                            3 => ("t-tok-v2", 7200_u64),
                            // Refreshed after concurrent 99991668 / 401 invalidation.
                            4 => ("t-tok-v3", 7200_u64),
                            // Refreshed during permanent failure check.
                            _ => ("t-tok-v4", 7200_u64),
                        };
                        (
                            StatusCode::OK,
                            Json(json!({
                                "code": 0,
                                "msg": "ok",
                                "tenant_access_token": token,
                                "expire": expire,
                            })),
                        )
                    },
                ),
            )
            .route(
                "/open-apis/im/v1/test-retry",
                post(
                    |State(state): State<MockAuthState>, headers: HeaderMap| async move {
                        state.api_hits.fetch_add(1, Ordering::SeqCst);
                        let auth = headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_owned();
                        if auth == "Bearer t-tok-v1" {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "code": FEISHU_CODE_TOKEN_INVALID_1,
                                    "msg": format!("Invalid access token t-tok-v1 for {TEST_APP_SECRET}"),
                                })),
                            )
                        } else if auth == "Bearer t-tok-v2" {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "code": 0,
                                    "msg": "ok",
                                    "data": { "accepted": true },
                                })),
                            )
                        } else {
                            (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({
                                    "code": FEISHU_CODE_TOKEN_INVALID_2,
                                    "msg": format!("unexpected token {auth}"),
                                })),
                            )
                        }
                    },
                ),
            )
            .route(
                "/open-apis/im/v1/test-concurrent-401",
                post(|headers: HeaderMap| async move {
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    if auth == "Bearer t-tok-v2" {
                        // Brief delay so concurrent callers both observe invalidation before refresh completes.
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({
                                "code": FEISHU_CODE_TOKEN_INVALID_2,
                                "msg": "token expired",
                            })),
                        )
                    } else if auth == "Bearer t-tok-v3" {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "code": 0,
                                "msg": "ok",
                                "data": { "ok": true },
                            })),
                        )
                    } else {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "code": 400, "msg": "bad" })),
                        )
                    }
                }),
            )
            .route(
                "/open-apis/im/v1/test-always-invalid",
                post(
                    |State(state): State<MockAuthState>, headers: HeaderMap| async move {
                        state.permanent_fail_hits.fetch_add(1, Ordering::SeqCst);
                        let auth = headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default();
                        (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({
                                "code": FEISHU_CODE_TOKEN_INVALID_1,
                                "msg": format!("rejected {auth} secret={TEST_APP_SECRET}"),
                            })),
                        )
                    },
                ),
            )
            .route(
                "/open-apis/bot/v3/info",
                get(
                    |State(state): State<MockAuthState>, headers: HeaderMap| async move {
                        let auth = headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default();
                        assert!(auth.starts_with("Bearer t-tok-"));
                        state.bot_info_hits.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::OK,
                            Json(json!({
                                "code": 0,
                                "msg": "ok",
                                "bot": {
                                    "open_id": "ou_feishu_bot_open_id_42",
                                    "app_name": "Pi Agent Bot",
                                },
                            })),
                        )
                    },
                ),
            )
            .with_state(state);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock Feishu HTTP server");
        let addr = listener.local_addr().expect("mock server local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn token_cache_refreshes_before_expiry_and_retries_once_on_99991663_without_leaking_secret()
     {
        let state = MockAuthState::default();
        let base_url = spawn_mock_server(state.clone()).await;

        let options = FeishuOptions {
            domain: base_url,
            app_id: TEST_APP_ID.to_owned(),
            app_secret: Some(TEST_APP_SECRET.to_owned()),
            ..FeishuOptions::default()
        };
        let options_debug = format!("{options:?}");
        assert!(
            !options_debug.contains(TEST_APP_SECRET),
            "FeishuOptions Debug must redact app_secret: {options_debug}"
        );

        let client = FeishuAuthClient::from_options(&options).expect("construct FeishuAuthClient");

        // 1. First fetch returns expire = 240s (< 5m lead time), so the next call refreshes before expiry.
        let tok0 = client
            .tenant_access_token()
            .await
            .expect("fetch expiring-soon token");
        assert_eq!(tok0, "t-tok-expiring-soon");
        assert_eq!(state.token_hits.load(Ordering::SeqCst), 1);

        let tok1 = client
            .tenant_access_token()
            .await
            .expect("refresh before 5-minute expiry window");
        assert_eq!(tok1, "t-tok-v1");
        assert_eq!(state.token_hits.load(Ordering::SeqCst), 2);

        // 2. Full 7200s token is cached on subsequent calls without hitting the auth endpoint.
        let tok1_cached = client
            .tenant_access_token()
            .await
            .expect("read cached tenant token");
        assert_eq!(tok1_cached, "t-tok-v1");
        assert_eq!(state.token_hits.load(Ordering::SeqCst), 2);

        // Verify FeishuAuthClient Debug redacts both app_secret and cached tenant_access_token.
        let client_debug = format!("{client:?}");
        assert!(
            !client_debug.contains(TEST_APP_SECRET),
            "FeishuAuthClient Debug must never contain app_secret: {client_debug}"
        );
        assert!(
            !client_debug.contains("t-tok-v1"),
            "FeishuAuthClient Debug must never contain tenant_access_token: {client_debug}"
        );

        // 3. Review Focus #1: REST call returns Feishu 99991663 on t-tok-v1 -> invalidates, refreshes once to t-tok-v2, retries transparently.
        let payload = client
            .with_bearer_retry(|token| {
                let client = client.clone();
                async move {
                    let resp = client
                        .http()
                        .post(client.api_url("/open-apis/im/v1/test-retry"))
                        .bearer_auth(&token)
                        .send()
                        .await
                        .map_err(|err| client.map_reqwest_error(err, Some(&token)))?;
                    let status = resp.status();
                    let bytes = resp
                        .bytes()
                        .await
                        .map_err(|err| client.map_reqwest_error(err, Some(&token)))?;
                    client.parse_feishu_json_response(status, None, &bytes, Some(&token))
                }
            })
            .await
            .expect("99991663 must invalidate, refresh once, and succeed on retry");
        assert_eq!(payload["data"]["accepted"], json!(true));
        assert_eq!(state.api_hits.load(Ordering::SeqCst), 2);
        assert_eq!(state.token_hits.load(Ordering::SeqCst), 3);

        // 4. Concurrent 401 / 99991668 failures share a single-flight token refresh (hit count advances by 1 only).
        let call_concurrent = || {
            let client = client.clone();
            async move {
                client
                    .with_bearer_retry(|token| {
                        let client = client.clone();
                        async move {
                            let resp = client
                                .http()
                                .post(client.api_url("/open-apis/im/v1/test-concurrent-401"))
                                .bearer_auth(&token)
                                .send()
                                .await
                                .map_err(|err| client.map_reqwest_error(err, Some(&token)))?;
                            let status = resp.status();
                            let bytes = resp
                                .bytes()
                                .await
                                .map_err(|err| client.map_reqwest_error(err, Some(&token)))?;
                            client.parse_feishu_json_response(status, None, &bytes, Some(&token))
                        }
                    })
                    .await
            }
        };
        let (r1, r2) = tokio::join!(call_concurrent(), call_concurrent());
        assert_eq!(r1.expect("concurrent call 1")["data"]["ok"], json!(true));
        assert_eq!(r2.expect("concurrent call 2")["data"]["ok"], json!(true));
        assert_eq!(
            state.token_hits.load(Ordering::SeqCst),
            4,
            "single-flight refresh must issue exactly one token request for concurrent invalidations"
        );

        // 5. Persistent 99991663 retries exactly once (2 total attempts) and never leaks secret or token in error strings.
        let err = client
            .with_bearer_retry(|token| {
                let client = client.clone();
                async move {
                    let resp = client
                        .http()
                        .post(client.api_url("/open-apis/im/v1/test-always-invalid"))
                        .bearer_auth(&token)
                        .send()
                        .await
                        .map_err(|err| client.map_reqwest_error(err, Some(&token)))?;
                    let status = resp.status();
                    let bytes = resp
                        .bytes()
                        .await
                        .map_err(|err| client.map_reqwest_error(err, Some(&token)))?;
                    client.parse_feishu_json_response(status, None, &bytes, Some(&token))
                }
            })
            .await
            .expect_err("persistent invalid token must fail after single retry");
        assert_eq!(state.permanent_fail_hits.load(Ordering::SeqCst), 2);
        let err_display = err.to_string();
        let err_debug = format!("{err:?}");
        for forbidden in [TEST_APP_SECRET, "t-tok-v3", "t-tok-v4"] {
            assert!(
                !err_display.contains(forbidden),
                "error Display leaked {forbidden}: {err_display}"
            );
            assert!(
                !err_debug.contains(forbidden),
                "error Debug leaked {forbidden}: {err_debug}"
            );
        }
    }

    #[tokio::test]
    async fn bot_identity_caches_bot_open_id_and_resolves_feishu_lark_and_custom_domains() {
        // Domain resolution
        let feishu = FeishuOptions {
            domain: "feishu".to_owned(),
            ..FeishuOptions::default()
        };
        assert_eq!(feishu.resolve_base_url().unwrap(), FEISHU_OPEN_BASE_URL);

        let lark = FeishuOptions {
            domain: "Lark".to_owned(),
            ..FeishuOptions::default()
        };
        assert_eq!(lark.resolve_base_url().unwrap(), LARK_OPEN_BASE_URL);

        let custom = FeishuOptions {
            domain: "http://127.0.0.1:9090///".to_owned(),
            ..FeishuOptions::default()
        };
        assert_eq!(custom.resolve_base_url().unwrap(), "http://127.0.0.1:9090");

        let custom_https = FeishuOptions {
            domain: "https://proxy.example.com/feishu/".to_owned(),
            ..FeishuOptions::default()
        };
        assert_eq!(
            custom_https.resolve_base_url().unwrap(),
            "https://proxy.example.com/feishu"
        );

        let invalid = FeishuOptions {
            domain: "ftp://invalid.example.com".to_owned(),
            ..FeishuOptions::default()
        };
        assert!(invalid.resolve_base_url().is_err());

        // Attachment dir override & FeishuCardMode serde compatibility
        let with_dir = FeishuOptions {
            attachment_dir: Some(PathBuf::from("/tmp/custom-feishu-attachments")),
            ..FeishuOptions::default()
        };
        assert_eq!(
            with_dir.resolve_attachment_dir(),
            PathBuf::from("/tmp/custom-feishu-attachments")
        );
        assert_eq!(
            serde_json::from_str::<FeishuCardMode>("\"auto\"").unwrap(),
            FeishuCardMode::Auto
        );
        assert_eq!(
            serde_json::from_str::<FeishuCardMode>("\"cardkit\"").unwrap(),
            FeishuCardMode::CardKit
        );
        assert_eq!(
            serde_json::from_str::<FeishuCardMode>("\"cardKit\"").unwrap(),
            FeishuCardMode::CardKit
        );
        assert_eq!(
            serde_json::from_str::<FeishuCardMode>("\"patch\"").unwrap(),
            FeishuCardMode::Patch
        );

        // Spec §6.1 JSON schema compatibility & deny_unknown_fields check
        let spec_options: FeishuOptions = serde_json::from_value(json!({
            "enabled": true,
            "domain": "feishu",
            "appId": "cli_xxxxxxxxxxxx",
            "appSecretEnv": "FEISHU_APP_SECRET",
            "cardMode": "auto",
            "followUpWithoutMention": false,
            "throttleMs": 300,
            "maxInboundImageBytes": 10_485_760_u64,
            "maxInboundFileBytes": 20_971_520_u64
        }))
        .expect("deserialize Spec §6.1 FeishuOptions");
        assert_eq!(spec_options.channel_id, crate::FEISHU_CHANNEL_ID);
        assert_eq!(spec_options.attachment_retention_days, 7);
        assert!(
            serde_json::from_value::<FeishuOptions>(json!({ "unknownField": 1 })).is_err(),
            "unknown FeishuOptions fields must be rejected"
        );

        // Bot identity probe & caching
        let state = MockAuthState::default();
        let base_url = spawn_mock_server(state.clone()).await;
        let options = FeishuOptions {
            domain: base_url,
            app_id: TEST_APP_ID.to_owned(),
            app_secret: Some(TEST_APP_SECRET.to_owned()),
            ..FeishuOptions::default()
        };
        assert_eq!(options.resolve_app_secret().unwrap(), TEST_APP_SECRET);

        let client = FeishuAuthClient::from_options(&options).expect("construct FeishuAuthClient");
        let first = client.bot_open_id().await.expect("probe bot_open_id");
        assert_eq!(first.as_deref(), Some("ou_feishu_bot_open_id_42"));
        assert_eq!(state.bot_info_hits.load(Ordering::SeqCst), 1);

        let second = client.bot_open_id().await.expect("read cached bot_open_id");
        assert_eq!(second.as_deref(), Some("ou_feishu_bot_open_id_42"));
        assert_eq!(
            state.bot_info_hits.load(Ordering::SeqCst),
            1,
            "bot_open_id must be served from cache on subsequent calls"
        );
    }
}
