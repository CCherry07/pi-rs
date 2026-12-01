use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use futures::StreamExt;
use serde_json::{Value, json};

pub const STATIC_AUTHORIZATION: &str = "Bearer parity-token";

pub struct Server {
    pub url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn spawn(router: axum::Router) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { url, task }
    }
}

pub struct SetupPingFixture {
    pub server: Server,
    pongs: Arc<AtomicUsize>,
}

impl SetupPingFixture {
    pub async fn spawn() -> Self {
        let pongs = Arc::new(AtomicUsize::new(0));
        let observed = pongs.clone();
        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::any(move |method: Method, body: Bytes| {
                let observed = observed.clone();
                async move {
                    match method {
                        Method::POST => {
                            let message: Value = serde_json::from_slice(&body).unwrap();
                            match message.get("method").and_then(Value::as_str) {
                                Some("initialize") => {
                                    let id = message["id"].clone();
                                    let first = Ok::<_, Infallible>(
                                        "data: {\"jsonrpc\":\"2.0\",\"id\":\"setup-ping\",\"method\":\"ping\"}\n\n"
                                            .to_owned(),
                                    );
                                    let tail = futures::stream::once(async move {
                                        tokio::time::sleep(Duration::from_millis(50)).await;
                                        Ok::<_, Infallible>(format!(
                                            "data: {}\n\n",
                                            json!({"jsonrpc":"2.0","id":id,"result":{
                                                "protocolVersion":"2025-11-25",
                                                "capabilities":{},
                                                "serverInfo":{"name":"setup-parity","version":"1"}
                                            }})
                                        ))
                                    });
                                    Response::builder()
                                        .header(header::CONTENT_TYPE, "text/event-stream")
                                        .header("mcp-session-id", "setup-session")
                                        .body(Body::from_stream(
                                            futures::stream::iter([first]).chain(tail),
                                        ))
                                        .unwrap()
                                }
                                Some("notifications/initialized") => Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .body(Body::empty())
                                    .unwrap(),
                                None if message["id"] == "setup-ping" => {
                                    assert_eq!(message["result"], json!({}));
                                    observed.fetch_add(1, Ordering::SeqCst);
                                    Response::builder()
                                        .status(StatusCode::ACCEPTED)
                                        .body(Body::empty())
                                        .unwrap()
                                }
                                other => panic!("unexpected setup parity POST: {other:?}"),
                            }
                        }
                        Method::GET => Response::builder()
                            .status(StatusCode::METHOD_NOT_ALLOWED)
                            .body(Body::empty())
                            .unwrap(),
                        Method::DELETE => Response::new(Body::empty()),
                        _ => unreachable!(),
                    }
                }
            }),
        );
        Self {
            server: Server::spawn(router).await,
            pongs,
        }
    }

    pub fn pongs(&self) -> usize {
        self.pongs.load(Ordering::SeqCst)
    }
}

pub struct HeaderFailureFixture {
    pub server: Server,
    ping_session: Arc<Mutex<Option<String>>>,
    common_session: Arc<Mutex<Option<String>>>,
    common_seen: Arc<tokio::sync::Notify>,
}

impl HeaderFailureFixture {
    pub async fn spawn() -> Self {
        let ping_session = Arc::new(Mutex::new(None));
        let observed = ping_session.clone();
        let common_session = Arc::new(Mutex::new(None));
        let common = common_session.clone();
        let common_seen = Arc::new(tokio::sync::Notify::new());
        let seen = common_seen.clone();
        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::any(move |method: Method, headers: HeaderMap, body: Bytes| {
                let observed = observed.clone();
                async move {
                    match method {
                        Method::POST => {
                            let message: Value = serde_json::from_slice(&body).unwrap();
                            match message.get("method").and_then(Value::as_str) {
                                Some("initialize") => json_response(
                                    &message["id"],
                                    json!({
                                        "protocolVersion":"2025-11-25",
                                        "capabilities":{},
                                        "serverInfo":{"name":"headers-first","version":"1"}
                                    }),
                                    "initial-session",
                                ),
                                Some("notifications/initialized") => Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .header(header::CONTENT_TYPE, "application/json")
                                    .header("mcp-session-id", "captured-before-body")
                                    .body(Body::from("not-json"))
                                    .unwrap(),
                                Some("ping") => {
                                    *observed.lock().unwrap() =
                                        text_header(&headers, "mcp-session-id");
                                    json_response(&message["id"], json!({}), "captured-before-body")
                                }
                                other => panic!("unexpected header parity POST: {other:?}"),
                            }
                        }
                        Method::GET => {
                            *common.lock().unwrap() = text_header(&headers, "mcp-session-id");
                            seen.notify_one();
                            Response::builder()
                                .status(StatusCode::METHOD_NOT_ALLOWED)
                                .body(Body::empty())
                                .unwrap()
                        }
                        Method::DELETE => Response::new(Body::empty()),
                        _ => unreachable!(),
                    }
                }
            }),
        );
        Self {
            server: Server::spawn(router).await,
            ping_session,
            common_session,
            common_seen,
        }
    }

    pub async fn wait_common(&self) {
        tokio::time::timeout(Duration::from_secs(2), self.common_seen.notified())
            .await
            .expect("common GET after successful notification headers");
        assert_eq!(
            self.common_session.lock().unwrap().as_deref(),
            Some("captured-before-body")
        );
    }

    pub fn ping_session(&self) -> Option<String> {
        self.ping_session.lock().unwrap().clone()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModernObservation {
    pub protocol: Option<String>,
    pub method: Option<String>,
    pub name: Option<String>,
    pub tenant: Option<String>,
}

pub struct ModernHeadersFixture {
    pub server: Server,
    call: Arc<Mutex<Option<ModernObservation>>>,
}

impl ModernHeadersFixture {
    pub async fn spawn() -> Self {
        let call = Arc::new(Mutex::new(None));
        let observed = call.clone();
        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::any(move |method: Method, headers: HeaderMap, body: Bytes| {
                let observed = observed.clone();
                async move {
                    match method {
                        Method::POST => {
                            let message: Value = serde_json::from_slice(&body).unwrap();
                            match message.get("method").and_then(Value::as_str) {
                                Some("server/discover") => json_response(
                                    &message["id"],
                                    json!({
                                        "resultType":"complete",
                                        "supportedVersions":["2026-07-28"],
                                        "capabilities":{"tools":{}}
                                    }),
                                    "modern-session",
                                ),
                                Some("initialize") => json_response(
                                    &message["id"],
                                    json!({
                                        "protocolVersion":"2026-07-28",
                                        "capabilities":{"tools":{}},
                                        "serverInfo":{"name":"modern-parity","version":"1"}
                                    }),
                                    "modern-session",
                                ),
                                Some("notifications/initialized") => Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .body(Body::empty())
                                    .unwrap(),
                                Some("tools/list") => json_response(
                                    &message["id"],
                                    json!({"tools":[{"name":"echo","inputSchema":{
                                        "type":"object","properties":{"tenant":{
                                            "type":"string","x-mcp-header":"Tenant"
                                        }}
                                    }}]}),
                                    "modern-session",
                                ),
                                Some("tools/call") => {
                                    *observed.lock().unwrap() = Some(ModernObservation {
                                        protocol: text_header(&headers, "mcp-protocol-version"),
                                        method: text_header(&headers, "mcp-method"),
                                        name: text_header(&headers, "mcp-name"),
                                        tenant: text_header(&headers, "mcp-param-tenant"),
                                    });
                                    json_response(
                                        &message["id"],
                                        json!({"content":[]}),
                                        "modern-session",
                                    )
                                }
                                other => panic!("unexpected modern parity POST: {other:?}"),
                            }
                        }
                        Method::GET => Response::builder()
                            .status(StatusCode::METHOD_NOT_ALLOWED)
                            .body(Body::empty())
                            .unwrap(),
                        Method::DELETE => Response::new(Body::empty()),
                        _ => unreachable!(),
                    }
                }
            }),
        );
        Self {
            server: Server::spawn(router).await,
            call,
        }
    }

    pub fn call(&self) -> ModernObservation {
        self.call.lock().unwrap().clone().unwrap()
    }
}

pub struct AuthRejectionFixture {
    pub server: Server,
    requests: Arc<AtomicUsize>,
    authorization: Arc<Mutex<Vec<Option<String>>>>,
}

impl AuthRejectionFixture {
    pub async fn spawn(status: StatusCode, challenge: Option<&'static str>) -> Self {
        let requests = Arc::new(AtomicUsize::new(0));
        let authorization = Arc::new(Mutex::new(Vec::new()));
        let request_count = requests.clone();
        let observed = authorization.clone();
        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::any(move |headers: HeaderMap| {
                let request_count = request_count.clone();
                let observed = observed.clone();
                async move {
                    request_count.fetch_add(1, Ordering::SeqCst);
                    observed
                        .lock()
                        .unwrap()
                        .push(text_header(&headers, header::AUTHORIZATION.as_str()));
                    let mut response = Response::builder().status(status);
                    if let Some(challenge) = challenge {
                        response = response.header(header::WWW_AUTHENTICATE, challenge);
                    }
                    response.body(Body::empty()).unwrap()
                }
            }),
        );
        Self {
            server: Server::spawn(router).await,
            requests,
            authorization,
        }
    }

    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    pub fn authorization(&self) -> Vec<Option<String>> {
        self.authorization.lock().unwrap().clone()
    }
}

pub fn cr_line_transcript(limit: usize) -> [Vec<u8>; 3] {
    let prefix = "{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"params\":{\"pad\":\"";
    let suffix = "\"}}\r\n";
    let fixed = prefix.len() + suffix.len() - 1;
    assert!(limit >= fixed);
    let exact = format!("{prefix}{}{suffix}", "x".repeat(limit - fixed));
    let oversized = format!("{prefix}{}{suffix}", "x".repeat(limit + 1 - fixed));
    assert_eq!(exact.len() - 1, limit);
    assert_eq!(oversized.len() - 1, limit + 1);
    let recovery = b"{\"jsonrpc\":\"2.0\",\"method\":\"ping\"}\n".to_vec();
    [exact.into_bytes(), oversized.into_bytes(), recovery]
}

fn json_response(id: &Value, result: Value, session: &str) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header("mcp-session-id", session)
        .body(Body::from(
            serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"result":result})).unwrap(),
        ))
        .unwrap()
}

fn text_header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}
